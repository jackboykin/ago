use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, thread};

mod json;

use json::{member, members, string};

const USAGE: &str = "\
ago: what earlier sessions said, and how long ago.

    ago                 the last sessions in this repository
    ago <words>         search every session of this repository
    ago @<id>           outline a session: what was asked, and its last reply
    ago @<id>:<line>    one line whole, tool output included, with its neighbors
    ago -r @<id>        go on with a session in claude: one from another
                        machine, or one claude has deleted, starts a fork here
      -a                every repository
      -n <count>        sessions to show (default 5)

A word matches as written, in either letter case; quote a phrase to keep it
together. A session is evidence about its day, not about today: each result
says how old it is and how many commits have landed since.
";

// Every output opens with this, and tool output that opens with it stays out
// of the extract, so a search never finds an earlier search.
const MARK: &str = "ago ·";
const CLIP: usize = 300;
const WHOLE: usize = usize::MAX;

// The cache is named after this source, so a change to it starts a fresh one.
const STAMP: u64 = {
    let src = [
        include_bytes!("main.rs").as_slice(),
        include_bytes!("json.rs"),
    ];
    let (mut hash, mut i, mut j) = (0xcbf2_9ce4_8422_2325_u64, 0, 0);
    while i < src.len() {
        while j < src[i].len() {
            hash = (hash ^ src[i][j] as u64).wrapping_mul(0x100_0000_01b3);
            j += 1;
        }
        (i, j) = (i + 1, 0);
    }
    hash
};

const WRITES: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];
const ARGS: [&str; 12] = [
    "command",
    "code",
    "file_path",
    "notebook_path",
    "path",
    "pattern",
    "query",
    "url",
    "prompt",
    "message",
    "description",
    "skill",
];

struct Options {
    everywhere: bool,
    resume: bool,
    count: usize,
    asking: String,
    host: String,
    dir: String,
    root: Option<String>,
    repos: Vec<Repo>,
}

struct Repo {
    host: String,
    top: String,
    root: String,
}

struct Session {
    name: String,
    host: String,
    raw: PathBuf,
    ext: PathBuf,
    end: SystemTime,
}

fn main() -> ExitCode {
    let mut opts = Options {
        everywhere: false,
        resume: false,
        count: 5,
        asking: String::new(),
        host: host(),
        dir: env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default(),
        root: None,
        repos: Vec::new(),
    };
    let mut words = Vec::new();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-a" => opts.everywhere = true,
            "-r" => opts.resume = true,
            "-n" => {
                opts.count = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(opts.count)
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ => words.push(arg),
        }
    }
    opts.asking = env::var("AGO_SELF")
        .or_else(|_| env::var("CLAUDE_CODE_SESSION_ID"))
        .unwrap_or_default();

    let home = env::home_dir().unwrap_or_default();
    let dir = |var: &str, or: &str| env::var_os(var).map_or_else(|| home.join(or), PathBuf::from);
    let store = env::var_os("AGO_STORE").map_or_else(
        || dir("XDG_DATA_HOME", ".local/share").join("ago"),
        PathBuf::from,
    );
    let cache = cache(&env::var_os("AGO_CACHE").map_or_else(
        || dir("XDG_CACHE_HOME", ".cache").join("ago"),
        PathBuf::from,
    ));

    let claude = dir("CLAUDE_CONFIG_DIR", ".claude").join("projects");
    let mine = store.join(&opts.host).join("claude");
    mirror(&claude, &mine);
    let (sessions, grown) = derive(&store, &cache);
    opts.root = observe(&store, &mut opts, &sessions, &grown);

    let at = words.first().and_then(|w| w.strip_prefix('@'));
    let out = match at {
        Some(at) if opts.resume => resume(&sessions, &opts, at, &mine, &claude),
        _ if opts.resume => Err("which session? ago -r @<id>".into()),
        Some(at) => read(&sessions, &opts, at),
        None if words.is_empty() => tail(&sessions, &opts),
        None => search(&sessions, &opts, &words),
    };
    match out {
        Ok(out) => {
            io::stdout().write_all(out.as_bytes()).ok();
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("ago: {why}");
            ExitCode::FAILURE
        }
    }
}

fn cache(base: &Path) -> PathBuf {
    let mine = format!("v{STAMP:016x}");
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let old = name.to_str().and_then(|n| n.strip_prefix('v'));
        if name != *mine
            && old.is_some_and(|h| !h.is_empty() && h.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            fs::remove_dir_all(entry.path()).ok();
        }
    }
    base.join(mine)
}

fn host() -> String {
    let named = env::var("COMPUTERNAME").ok().or_else(|| {
        let out = Command::new("uname").arg("-n").output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    });
    named
        .and_then(|n| n.split('.').next().map(String::from))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "here".into())
}

fn each<'a, T: Sync, R: Send>(xs: &'a [T], f: impl Fn(&'a T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let threads = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(xs.len());
    let mut out: Vec<(usize, R)> = thread::scope(|s| {
        let work = || {
            let mut done = Vec::new();
            loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(x) = xs.get(i) else { break done };
                done.push((i, f(x)));
            }
        };
        let workers: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_default())
            .collect()
    });
    out.sort_by_key(|&(i, _)| i);
    out.into_iter().map(|(_, r)| r).collect()
}

fn transcripts(dir: &Path, found: &mut Vec<(PathBuf, Metadata)>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, Ok(kind)) = (entry.path(), entry.file_type()) else {
            continue;
        };
        if kind.is_dir() {
            transcripts(&path, found);
        } else if kind.is_file()
            && path.extension().is_some_and(|e| e == "jsonl")
            && let Ok(meta) = entry.metadata()
        {
            found.push((path, meta));
        }
    }
}

fn mirror(src: &Path, dst: &Path) {
    let mut found = Vec::new();
    transcripts(src, &mut found);
    let grown = each(&found, |(path, meta)| {
        grow(
            path,
            &dst.join(path.strip_prefix(src).unwrap_or(path)),
            meta,
        )
    });
    for (why, (path, _)) in grown
        .iter()
        .zip(&found)
        .filter_map(|(r, f)| Some((r.as_ref().err()?, f)))
    {
        eprintln!("ago: {}: {why}", path.display());
    }
}

// Transcripts only grow, so two runs at once copy the same bytes to the same
// offset. Nothing is locked.
fn grow(src: &Path, dst: &Path, meta: &Metadata) -> io::Result<()> {
    let have = match fs::metadata(dst) {
        Ok(m) if m.len() >= meta.len() && m.modified().ok() == meta.modified().ok() => {
            return Ok(());
        }
        Ok(m) => m.len(),
        Err(_) => 0,
    };
    fs::create_dir_all(dst.parent().unwrap_or(dst))?;
    let mut out = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dst)?;
    out.set_permissions(meta.permissions())?;
    if meta.len() > have {
        let mut src = File::open(src)?;
        src.seek(SeekFrom::Start(have))?;
        out.seek(SeekFrom::Start(have))?;
        io::copy(&mut src.take(meta.len() - have), &mut out)?;
    }
    out.set_modified(meta.modified()?)
}

fn derive(store: &Path, cache: &Path) -> (Vec<Session>, Vec<bool>) {
    let mut found = Vec::new();
    transcripts(store, &mut found);
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let sessions: Vec<Session> = found
        .into_iter()
        .filter_map(|(raw, meta)| {
            let within = raw.strip_prefix(store).ok()?;
            Some(Session {
                name: raw.file_stem()?.to_string_lossy().into_owned(),
                host: within.iter().next()?.to_string_lossy().into_owned(),
                ext: cache.join(within).with_extension("txt"),
                end: meta.modified().ok()?,
                raw,
            })
        })
        .collect();
    let grown = each(&sessions, extend);
    for (why, s) in grown
        .iter()
        .zip(&sessions)
        .filter_map(|(r, s)| Some((r.as_ref().err()?, s)))
    {
        eprintln!("ago: {}: {why}", s.raw.display());
    }
    let grown = grown
        .iter()
        .map(|r| *r.as_ref().unwrap_or(&false))
        .collect();
    (sessions, grown)
}

// A transcript names a directory, which means nothing on another machine. So
// beside its transcripts each machine keeps `top \t root` for the working
// trees its sessions ran in: where the tree is, and the first commit of its
// history, which every clone of it shares.
fn observe(
    store: &Path,
    opts: &mut Options,
    sessions: &[Session],
    grown: &[bool],
) -> Option<String> {
    for entry in fs::read_dir(store).into_iter().flatten().flatten() {
        let host = entry.file_name().to_string_lossy().into_owned();
        let known = fs::read_to_string(entry.path().join("repos")).unwrap_or_default();
        opts.repos.extend(known.lines().filter_map(|line| {
            let (top, root) = line.split_once('\t')?;
            Some(Repo {
                host: host.clone(),
                top: top.into(),
                root: root.into(),
            })
        }));
    }
    let mine = store.join(&opts.host).join("repos");
    let first = !mine.exists();
    let mut dirs = vec![opts.dir.clone()];
    for (s, _) in sessions
        .iter()
        .zip(grown)
        .filter(|(s, grown)| s.host == opts.host && (first || **grown))
    {
        let cwd = s.load().cwd;
        if !cwd.is_empty() && !dirs.contains(&cwd) {
            dirs.push(cwd);
        }
    }
    let seen = each(&dirs, |dir| probe(dir, opts.repo(&opts.host, dir)));
    let mut new = String::new();
    for (dir, (top, root)) in dirs
        .iter()
        .zip(&seen)
        .filter_map(|(d, s)| Some((d, s.as_ref()?)))
    {
        if opts
            .repo(&opts.host, dir)
            .is_none_or(|r| r.top != *top || r.root != *root)
        {
            writeln!(new, "{top}\t{root}").ok();
            opts.repos.push(Repo {
                host: opts.host.clone(),
                top: top.clone(),
                root: root.clone(),
            });
        }
    }
    if first || !new.is_empty() {
        let wrote = fs::create_dir_all(mine.parent().unwrap_or(&mine))
            .and_then(|()| File::options().append(true).create(true).open(&mine))
            .and_then(|mut out| out.write_all(new.as_bytes()));
        if let Err(why) = wrote {
            eprintln!("ago: {}: {why}", mine.display());
        }
    }
    seen.into_iter().next().flatten().map(|(_, root)| root)
}

fn probe(dir: &str, known: Option<&Repo>) -> Option<(String, String)> {
    let at = Path::new(dir);
    let top = |prefix: &str| {
        let prefix = prefix.lines().next().unwrap_or("").trim_end_matches('/');
        Some(dir.strip_suffix(prefix)?.trim_end_matches('/').to_owned())
    };
    if let Some(repo) = known
        && let Some(prefix) = git(
            at,
            &[
                "rev-parse",
                "--show-prefix",
                &format!("{}^{{commit}}", repo.root),
            ],
        )
        && top(&prefix).as_ref() == Some(&repo.top)
    {
        return Some((repo.top.clone(), repo.root.clone()));
    }
    let prefix = git(at, &["rev-parse", "--show-prefix"])?;
    let roots = git(at, &["rev-list", "--max-parents=0", "HEAD"])?;
    Some((top(&prefix)?, roots.lines().min()?.to_owned()))
}

fn under(dir: &str, top: &str) -> bool {
    dir.strip_prefix(top)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '\\']))
}

impl Options {
    fn repo(&self, host: &str, dir: &str) -> Option<&Repo> {
        self.repos
            .iter()
            .filter(|r| r.host == host && under(dir, &r.top))
            .max_by_key(|r| r.top.len())
    }
}

fn extend(s: &Session) -> io::Result<bool> {
    if fs::metadata(&s.ext).and_then(|m| m.modified()).ok() == Some(s.end) {
        return Ok(false);
    }
    // A write cut short can leave the last record with only some of its lines,
    // so reading resumes one record back and writes the last one again.
    let old = fs::read(&s.ext).unwrap_or_default();
    let (mut read, mut last, mut keep) = (0, 0, 0);
    for line in lines(&old) {
        if line.off != last {
            (read, last, keep) = (last, line.off, line.start);
        }
    }
    let mut raw = File::open(&s.raw)?;
    let mode = raw.metadata()?.permissions();
    raw.seek(SeekFrom::Start(read))?;
    let more = scan(BufReader::new(raw), read, false);
    fs::create_dir_all(s.ext.parent().unwrap_or(&s.ext))?;
    let mut out = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&s.ext)?;
    out.set_permissions(mode)?;
    out.seek(SeekFrom::Start(keep as u64))?;
    out.write_all(&more)?;
    out.set_modified(s.end)?;
    Ok(true)
}

// A line of an extract is
//
//     off \t when \t kind \t text
//
// where off is the offset in the transcript at which the line's record ends.
// Lines of one record share it, and the last line's is how far the extract
// has read. A newline in text is stored as a vertical tab.
struct Line<'a> {
    n: usize,
    start: usize,
    lo: usize,
    off: u64,
    when: &'a [u8],
    kind: &'a [u8],
    text: &'a [u8],
}

fn lines(data: &[u8]) -> impl Iterator<Item = Line<'_>> {
    let mut at = 0;
    (1..)
        .map_while(move |n| {
            let start = at;
            at += data[start..].iter().position(|&c| c == b'\n')? + 1;
            Some((n, start, at - 1))
        })
        .filter_map(move |(n, start, end)| {
            let mut fields = data[start..end].splitn(4, |&c| c == b'\t');
            let off = str::from_utf8(fields.next()?).ok()?.parse().ok()?;
            let (when, kind, text) = (fields.next()?, fields.next()?, fields.next()?);
            Some(Line {
                n,
                start,
                lo: end - text.len(),
                off,
                when,
                kind,
                text,
            })
        })
}

fn scan(mut raw: impl BufRead, start: u64, full: bool) -> Vec<u8> {
    let (mut out, mut record, mut off) = (String::new(), Vec::new(), start);
    loop {
        record.clear();
        match raw.read_until(b'\n', &mut record) {
            Ok(n) if record.ends_with(b"\n") => off += n as u64,
            _ => return out.into_bytes(),
        }
        let said = events(&record, full);
        for (kind, text) in &said.events {
            if start == 0 && out.is_empty() && !said.cwd.is_empty() {
                writeln!(out, "{off}\t{}\tat\t{}", said.when, said.cwd).ok();
            }
            writeln!(out, "{off}\t{}\t{kind}\t{text}", said.when).ok();
        }
    }
}

#[derive(Default)]
struct Said {
    when: String,
    cwd: String,
    full: bool,
    events: Vec<(String, String)>,
}

impl Said {
    fn add(&mut self, kind: &str, text: &str, max: usize) {
        let text = text.replace('\r', "");
        let text = text.trim_start();
        let text = if self.full || text.len() <= max {
            text.trim_end().into()
        } else {
            cut(text, max)
        };
        if !text.is_empty() {
            self.events.push((kind.into(), text.replace('\n', "\x0b")));
        }
    }
}

fn events(record: &[u8], full: bool) -> Said {
    let mut said = Said {
        full,
        ..Said::default()
    };
    let (mut kind, mut text, mut role, mut message) = (String::new(), &b""[..], &b""[..], &b""[..]);
    let (mut skip, mut side) = (false, false);
    for (key, v) in members(record) {
        match key {
            b"time" | b"timestamp" => said.when = string(v, 64).split_whitespace().collect(),
            b"cwd" => said.cwd = string(v, WHOLE),
            b"kind" => kind = string(v, 64).split_whitespace().collect(),
            b"text" => text = v,
            b"type" => role = v,
            b"message" => message = v,
            b"isMeta" | b"isCompactSummary" => skip |= v == b"true",
            b"isSidechain" => side = v == b"true",
            _ => {}
        }
    }
    if !kind.is_empty() {
        said.add(&kind, &string(text, WHOLE), WHOLE);
        return said;
    }
    let who = match role {
        b"\"assistant\"" => "agent",
        b"\"user\"" if side => "task",
        b"\"user\"" => "user",
        _ => return said,
    };
    if skip {
        return said;
    }
    // What the harness says in the user's name opens with a tag:
    // <command-name>, <task-notification>.
    let speak = |said: &mut Said, text: String| {
        let tag = text
            .strip_prefix('<')
            .and_then(|t| t.split_once('>'))
            .map_or("", |(tag, _)| tag);
        if who == "agent"
            || tag.is_empty()
            || !tag.bytes().all(|c| c.is_ascii_lowercase() || c == b'-')
        {
            said.add(who, &text, WHOLE);
        }
    };
    let content = member(message, "content");
    if content.starts_with(b"\"") {
        speak(&mut said, string(content, WHOLE));
    }
    let limit = if full { WHOLE } else { 4096 };
    for (_, block) in members(content) {
        match member(block, "type") {
            b"\"text\"" => speak(&mut said, string(member(block, "text"), WHOLE)),
            b"\"tool_use\"" => {
                let (name, input) = (string(member(block, "name"), 64), member(block, "input"));
                let arg = |keys: &[&str]| {
                    keys.iter()
                        .map(|k| string(member(input, k), limit))
                        .find(|a| !a.is_empty())
                };
                if WRITES.contains(&name.as_str())
                    && let Some(path) = arg(&["file_path", "notebook_path"])
                {
                    said.add("edit", &path, WHOLE);
                } else if !runs_ago(&string(member(input, "command"), 4096)) {
                    let arg =
                        arg(&ARGS).unwrap_or_else(|| String::from_utf8_lossy(input).into_owned());
                    said.add("tool", &format!("{name} {arg}"), CLIP);
                }
            }
            b"\"tool_result\"" => {
                let content = member(block, "content");
                let mut text = string(content, limit);
                for (_, part) in members(content) {
                    text += &string(member(part, "text"), limit);
                }
                if !text.starts_with(MARK) {
                    said.add("out", &text, CLIP);
                }
            }
            _ => {}
        }
    }
    said
}

fn runs_ago(command: &str) -> bool {
    command.match_indices("ago").any(|(at, _)| {
        let before = command[..at].trim_end();
        (before.is_empty() || before.ends_with([';', '&', '|', '(']))
            && command[at + 3..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
    })
}

struct Extract<'a> {
    session: &'a Session,
    data: Vec<u8>,
    cwd: String,
    edits: Vec<String>,
}

impl Session {
    fn load(&self) -> Extract<'_> {
        let data = fs::read(&self.ext).unwrap_or_default();
        let (mut cwd, mut edits) = (String::new(), Vec::new());
        for line in lines(&data) {
            let text = || String::from_utf8_lossy(line.text).into_owned();
            match line.kind {
                b"at" => cwd = text(),
                b"edit" if !edits.contains(&text()) => edits.push(text()),
                _ => {}
            }
        }
        Extract {
            session: self,
            data,
            cwd,
            edits,
        }
    }

    fn asking(&self, opts: &Options) -> bool {
        !opts.asking.is_empty()
            && self.raw.iter().any(|part| {
                Path::new(part)
                    .file_stem()
                    .is_some_and(|p| p == &*opts.asking)
            })
    }

    fn id<'a>(&'a self, sessions: &[Session]) -> &'a str {
        let alone = |id: &str| {
            !sessions
                .iter()
                .any(|o| o.name != self.name && o.name.starts_with(id))
        };
        (8..self.name.len())
            .filter_map(|n| self.name.get(..n))
            .find(|id| alone(id))
            .unwrap_or(&self.name)
    }
}

impl Extract<'_> {
    fn here(&self, opts: &Options) -> bool {
        opts.everywhere || self.within(opts)
    }

    fn within(&self, opts: &Options) -> bool {
        let host = &self.session.host;
        match &opts.root {
            Some(root) => opts.repo(host, &self.cwd).is_some_and(|r| r.root == *root),
            None => *host == opts.host && under(&self.cwd, &opts.dir),
        }
    }

    fn head(&self, sessions: &[Session], opts: &Options) -> String {
        let home = env::home_dir().unwrap_or_default();
        let dir = match Path::new(&self.cwd).strip_prefix(&home) {
            _ if self.session.host != opts.host => format!("{}:{}", self.session.host, self.cwd),
            Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
            _ => self.cwd.clone(),
        };
        format!("@{}  {} · {dir}", self.session.id(sessions), self.age(opts))
    }

    fn age(&self, opts: &Options) -> String {
        let end = self.session.end;
        let secs = SystemTime::now()
            .duration_since(end)
            .map_or(0, |d| d.as_secs());
        let mut age = match secs {
            ..3600 => format!("{}m ago", secs / 60),
            3600..172_800 => format!("{}h ago", secs / 3600),
            _ => format!("{}d ago", secs / 86_400),
        };
        let end = end.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let Some(repo) = opts.repo(&self.session.host, &self.cwd) else {
            return age;
        };
        let mine: HashSet<&str> = self
            .edits
            .iter()
            .filter_map(|e| e.strip_prefix(repo.top.as_str())?.strip_prefix(['/', '\\']))
            .collect();
        // A rebase gives a commit a new commit date and keeps its author date,
        // so --since only narrows the walk and the count goes by author date.
        let since = format!("--since={end}");
        let mut log = vec![
            "-c",
            "core.quotePath=false",
            "log",
            &since,
            "--format=%x00%at",
            "HEAD",
        ];
        if !mine.is_empty() {
            log.push("--name-only");
        }
        // The session's own tree if this machine has it, else a tree here of
        // the same repository.
        let own = (self.session.host == opts.host).then_some(self.cwd.as_str());
        let here = (opts.root.as_ref() == Some(&repo.root)).then_some(opts.dir.as_str());
        let other = opts
            .repos
            .iter()
            .filter(|r| r.host == opts.host && r.root == repo.root)
            .map(|r| r.top.as_str());
        let Some(log) = own
            .into_iter()
            .chain(here)
            .chain(other)
            .find_map(|dir| git(Path::new(dir), &log))
        else {
            return age;
        };
        let (mut all, mut touched) = (0, 0);
        for commit in log.split('\0').skip(1) {
            let mut lines = commit.lines();
            if lines
                .next()
                .and_then(|at| at.parse().ok())
                .is_some_and(|at: u64| at > end)
            {
                all += 1;
                touched += usize::from(lines.any(|file| mine.contains(file)));
            }
        }
        if all == 0 {
            return age + " · no commits since";
        }
        write!(age, " · {all} commits since").ok();
        if !mine.is_empty() {
            write!(age, ", {touched} on files it edited").ok();
        }
        age
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let (send, answer) = mpsc::channel();
    thread::spawn(move || {
        let mut out = String::new();
        pipe.read_to_string(&mut out).ok();
        send.send(out).ok();
    });
    let out = answer.recv_timeout(Duration::from_secs(3));
    if out.is_err() {
        child.kill().ok();
    }
    out.ok()
        .filter(|_| child.wait().is_ok_and(|status| status.success()))
}

fn rank(kind: &str) -> usize {
    match kind {
        "user" => 0,
        "agent" | "note" => 1,
        "task" => 2,
        _ => 3,
    }
}

struct Hit {
    n: usize,
    mask: u64,
    kind: String,
    lo: usize,
    hi: usize,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let (first, rest) = needle.split_first()?;
    let mut at = 0;
    while let Some(i) = hay[at..].iter().position(|c| c == first) {
        at += i + 1;
        if hay[at..].starts_with(rest) {
            return Some(at - 1);
        }
    }
    None
}

struct Found<'a> {
    extract: Extract<'a>,
    low: Vec<u8>,
    lines: usize,
    holds: Vec<usize>,
    hits: Vec<Hit>,
}

fn search(sessions: &[Session], opts: &Options, words: &[String]) -> Result<String, String> {
    let terms: Vec<Vec<u8>> = words
        .iter()
        .take(64)
        .map(|w| w.to_ascii_lowercase().into_bytes())
        .collect();
    let found: Vec<Found> = each(sessions, |s| {
        let extract = s.load();
        if s.asking(opts) || !extract.here(opts) {
            return None;
        }
        let low = extract.data.to_ascii_lowercase();
        let (mut count, mut holds, mut hits) = (0, vec![0usize; terms.len()], Vec::new());
        for line in lines(&extract.data).filter(|l| l.kind != b"at") {
            count += 1;
            let (lo, hi) = (line.lo, line.lo + line.text.len());
            let mut mask = 0u64;
            for (i, term) in terms.iter().enumerate() {
                if find(&low[lo..hi], term).is_some() {
                    mask |= 1 << i;
                    holds[i] += 1;
                }
            }
            if mask != 0 {
                hits.push(Hit {
                    n: line.n,
                    mask,
                    kind: String::from_utf8_lossy(line.kind).into_owned(),
                    lo,
                    hi,
                });
            }
        }
        Some(Found {
            extract,
            low,
            lines: count,
            holds,
            hits,
        })
    })
    .into_iter()
    .flatten()
    .collect();

    let all: usize = found.iter().map(|f| f.lines).sum();
    let weights: Vec<f64> = (0..terms.len())
        .map(|i| {
            (1.0 + all as f64 / found.iter().map(|f| f.holds[i]).sum::<usize>().max(1) as f64).ln()
        })
        .collect();
    let weight = |mask: u64| -> f64 {
        weights
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, w)| w)
            .sum()
    };
    let mut got: Vec<(f64, bool, &Found)> = found
        .iter()
        .filter(|f| !f.hits.is_empty())
        .map(|f| {
            (
                weight(f.hits.iter().fold(0, |m, h| m | h.mask)),
                f.hits.iter().any(|h| rank(&h.kind) < 3),
                f,
            )
        })
        .collect();
    if got.is_empty() {
        return Err(format!("no session here says {}", words.join(" or ")));
    }
    got.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(b.2.extract.session.end.cmp(&a.2.extract.session.end))
    });
    let shown = &got[..opts.count.min(got.len())];
    let heads = each(shown, |(_, _, f)| f.extract.head(sessions, opts));

    let mut out = format!(
        "{MARK} {} of {} sessions that say {}\n",
        shown.len(),
        got.len(),
        words.join(", ")
    );
    for ((_, _, f), head) in shown.iter().zip(heads) {
        let mut best: Vec<&Hit> = f.hits.iter().collect();
        best.sort_by(|a, b| {
            weight(b.mask)
                .total_cmp(&weight(a.mask))
                .then(rank(&a.kind).cmp(&rank(&b.kind)))
                .then(a.n.cmp(&b.n))
        });
        best.truncate(3);
        best.sort_by_key(|h| h.n);
        writeln!(out, "{head}").ok();
        for hit in best {
            let line = &f.low[hit.lo..hit.hi];
            let at = terms
                .iter()
                .filter_map(|t| find(line, t))
                .min()
                .unwrap_or(0);
            let text = String::from_utf8_lossy(&f.extract.data[hit.lo..hit.hi]);
            let from = (at.saturating_sub(80)..=text.len())
                .find(|&from| text.is_char_boundary(from))
                .unwrap_or(0);
            let lead = if from > 0 { "…" } else { "" };
            writeln!(
                out,
                "  :{} {}  {lead}{}",
                hit.n,
                hit.kind,
                flat(&text[from..], 240)
            )
            .ok();
        }
    }
    Ok(out)
}

fn tail(sessions: &[Session], opts: &Options) -> Result<String, String> {
    let mut newest: Vec<&Session> = sessions.iter().collect();
    newest.sort_by_key(|s| std::cmp::Reverse(s.end));
    let mut shown = Vec::new();
    for s in newest {
        if shown.len() == opts.count {
            break;
        }
        let extract = s.load();
        if s.asking(opts) || !extract.here(opts) {
            continue;
        }
        let (mut asked, mut last, mut said) = (String::new(), String::new(), String::new());
        for line in lines(&extract.data) {
            match line.kind {
                b"user" => {
                    last = flat(&String::from_utf8_lossy(line.text), 200);
                    if asked.is_empty() {
                        asked.clone_from(&last);
                    }
                }
                b"agent" => said = flat(&String::from_utf8_lossy(line.text), 300),
                _ => {}
            }
        }
        if !asked.is_empty() {
            shown.push((extract, asked, last, said));
        }
    }
    if shown.is_empty() {
        return Ok(String::new());
    }
    let heads = each(&shown, |(extract, ..)| extract.head(sessions, opts));
    let mut out = format!(
        "{MARK} the last sessions here, newest first: the first and last thing asked (>) and the last reply (<). \
         `ago <words>` searches every session, `ago @id` outlines one, `ago @id:N` reads line N whole.\n"
    );
    for ((_, asked, last, said), head) in shown.iter().zip(heads) {
        writeln!(out, "{head}\n  > {asked}").ok();
        if last != asked {
            writeln!(out, "  > {last}").ok();
        }
        if !said.is_empty() {
            writeln!(out, "  < {said}").ok();
        }
    }
    Ok(out)
}

fn named<'a>(sessions: &'a [Session], id: &str) -> Result<&'a Session, String> {
    let mut named = sessions.iter().filter(|s| s.name.starts_with(id));
    match (named.next(), named.next()) {
        (Some(s), None) => Ok(s),
        (None, _) => Err(format!("no session begins with {id}")),
        _ => Err(format!("more than one session begins with {id}")),
    }
}

// Claude resumes a transcript in place, so this machine's own sessions resume
// from where claude keeps them. Any other is forked from the store, which
// stays a copy of what its machine wrote: the fork is a new session of this
// machine's, in its own tree of the session's repository.
fn resume(
    sessions: &[Session],
    opts: &Options,
    id: &str,
    mine: &Path,
    claude: &Path,
) -> Result<String, String> {
    let session = named(sessions, id)?;
    let own = session
        .raw
        .strip_prefix(mine)
        .ok()
        .map(|within| claude.join(within))
        .filter(|path| path.is_file());
    let cwd = session.load().cwd;
    let trees = opts.repo(&session.host, &cwd).into_iter().flat_map(|repo| {
        let rest = cwd[repo.top.len()..].trim_start_matches(['/', '\\']);
        let here = opts
            .repo(&opts.host, &opts.dir)
            .filter(|r| r.root == repo.root);
        let known = opts
            .repos
            .iter()
            .rev()
            .filter(|r| r.host == opts.host && r.root == repo.root);
        here.into_iter().chain(known).flat_map(move |r| {
            [
                Path::new(&r.top).join(rest).components().collect(),
                PathBuf::from(&r.top),
            ]
        })
    });
    let dir = (session.host == opts.host)
        .then(|| PathBuf::from(&cwd))
        .into_iter()
        .chain(trees)
        .find(|dir| dir.is_dir())
        .unwrap_or_else(|| PathBuf::from(&opts.dir));

    let mut run = Command::new("claude");
    run.current_dir(&dir)
        .arg("--resume")
        .arg(own.as_ref().unwrap_or(&session.raw));
    if own.is_none() {
        run.arg("--fork-session");
        eprintln!(
            "ago: {}:@{} goes on as a new session in {}",
            session.host,
            session.id(sessions),
            dir.display()
        );
    }
    Err(format!("claude: {}", replace(run)))
}

#[cfg(unix)]
fn replace(mut run: Command) -> io::Error {
    use std::os::unix::process::CommandExt;
    run.exec()
}

#[cfg(not(unix))]
fn replace(mut run: Command) -> io::Error {
    match run.status() {
        Ok(done) => std::process::exit(done.code().unwrap_or(1)),
        Err(why) => why,
    }
}

fn read(sessions: &[Session], opts: &Options, at: &str) -> Result<String, String> {
    let (id, want) = at.split_once(':').unwrap_or((at, ""));
    let session = named(sessions, id)?;
    let extract = session.load();
    let mut out = format!("{MARK} {}\n", extract.head(sessions, opts));
    let show = |out: &mut String, line: &Line, max: usize| {
        let (kind, text) = (
            String::from_utf8_lossy(line.kind),
            String::from_utf8_lossy(line.text),
        );
        writeln!(out, "  :{} {kind}  {}", line.n, flat(&text, max)).ok();
    };
    if want.is_empty() {
        for line in lines(&extract.data).filter(|l| matches!(l.kind, b"user" | b"task")) {
            show(&mut out, &line, 200);
        }
        if let Some(line) = lines(&extract.data).filter(|l| l.kind == b"agent").last() {
            show(&mut out, &line, 600);
        }
        return Ok(out);
    }
    let want: usize = want
        .parse()
        .map_err(|_| format!("{want} is not a line number"))?;
    // The extract clips tool traffic. The transcript between the offset before
    // the line's and its own holds the line whole, as the nth of its record.
    let (mut from, mut to, mut nth) = (0, 0, 0);
    for line in lines(&extract.data).take_while(|l| l.n <= want) {
        (from, to, nth) = if line.off == to {
            (from, to, nth + 1)
        } else {
            (to, line.off, 0)
        };
    }
    let mut whole = Vec::new();
    if let Ok(mut raw) = File::open(&session.raw) {
        raw.seek(SeekFrom::Start(from)).ok();
        whole = scan(BufReader::new(raw.take(to - from)), from, true);
    }
    let mut found = false;
    for line in lines(&extract.data)
        .skip_while(|l| l.n + 2 < want)
        .take_while(|l| l.n <= want + 2)
    {
        if line.n != want {
            show(&mut out, &line, 160);
            continue;
        }
        found = true;
        let text = lines(&whole).nth(nth).map_or(line.text, |l| l.text);
        let (kind, when) = (
            String::from_utf8_lossy(line.kind),
            String::from_utf8_lossy(line.when),
        );
        writeln!(
            out,
            "  :{} {kind} {when}\n{}",
            line.n,
            String::from_utf8_lossy(text).replace('\x0b', "\n")
        )
        .ok();
    }
    if found {
        Ok(out)
    } else {
        Err(format!("{} has no line {want}", session.id(sessions)))
    }
}

fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.into();
    }
    let end = (0..=max)
        .rev()
        .find(|&end| text.is_char_boundary(end))
        .unwrap_or(0);
    format!("{}…", &text[..end])
}

fn flat(text: &str, max: usize) -> String {
    cut(&text.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

#[cfg(test)]
mod tests;
