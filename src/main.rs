use std::collections::{HashMap, HashSet};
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
mod proto;

use json::{is_string, member, members, quote, string};

const USAGE: &str = "\
ago: what earlier sessions said, and how long ago.

    ago                 the last sessions in this repository
    ago <words>         search this repository's sessions
    ago @<id>           outline one: what was asked, and its last reply
    ago @<id> <words>   search within one session
    ago @<id>:<line>    one line whole, with its neighbors
    ago @<id>:<a..b>    a range of lines whole (a.. or ..b too)
    ago -r @<id>        go on with a session in its harness, for people not agents
    ago -k              only keep this machine's sessions, as each turn ends
      -a                every repository
      -n <count>        results to show (default 5, 0 for all)
      --kind <kinds>    only these kinds (comma-separated: user,agent,task,tool,out,edit,compact,note)
      -t <when>         time window (30m, 12h, 7d, 4w, 2026-12-01, or start..end)
      --tsv             tab-separated rows for scripts, rg, nu, duckdb, sqlite
      --hook agy        SessionStart hook wrapper for agy (reads stdin JSON)

Search matches each argument anywhere in a line, in any letter case, so
ago 'hash mismatch' is one phrase and ago hash mismatch is two words. A
session needs one match; more matches, and rarer ones, rank higher.

A session is evidence about its day, not about today: each result says how
old it is and how many commits have landed since.

Every session is also a file of tab-separated lines

    offset  time  kind  text

with kind one of cwd, user, agent, task, tool, out, edit or compact. The
files all sit below one directory. rg -n gives ago's line numbers, and -M
caps whole tool outputs:

    rg -n -M 300 <pattern> EXTRACTS
";

// Every output opens with this, and tool output that opens with it stays out
// of the extract, so a search never finds an earlier search.
const MARK: &str = "ago ·";
const WHOLE: usize = usize::MAX;

// The cache is named after this source, so a change to it starts a fresh one.
const STAMP: u64 = {
    let src = [
        include_bytes!("main.rs").as_slice(),
        include_bytes!("json.rs"),
        include_bytes!("proto.rs"),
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

const WRITES: [&str; 9] = [
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "edit_file",
    "write_file",
    "replace_file_content",
    "multi_replace_file_content",
    "write_to_file",
];
const WRITE_PATHS: [&str; 4] = ["file_path", "notebook_path", "Path", "TargetFile"];
const ARGS: [&str; 22] = [
    "command",
    "CommandLine",
    "code",
    "file_path",
    "notebook_path",
    "path",
    "Path",
    "TargetFile",
    "DirectoryPath",
    "SearchPath",
    "pattern",
    "query",
    "Query",
    "url",
    "Url",
    "prompt",
    "Prompt",
    "message",
    "Message",
    "description",
    "Description",
    "skill",
];

struct Options {
    everywhere: bool,
    resume: bool,
    keep: bool,
    tsv: bool,
    limit: Option<usize>,
    kinds: Vec<String>,
    since: Option<SystemTime>,
    until: Option<SystemTime>,
    asking: String,
    host: String,
    dir: String,
    root: Option<String>,
    repos: Vec<Repo>,
    cwds: HashMap<(String, String), String>,
}

struct Repo {
    host: String,
    top: String,
    root: String,
}

struct Session {
    name: String,
    host: String,
    harness: String,
    raw: PathBuf,
    ext: PathBuf,
    end: SystemTime,
}

fn main() -> ExitCode {
    let mut opts = Options {
        everywhere: false,
        resume: false,
        keep: false,
        tsv: false,
        limit: None,
        kinds: Vec::new(),
        since: None,
        until: None,
        asking: String::new(),
        host: host(),
        dir: env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default(),
        root: None,
        repos: Vec::new(),
        cwds: HashMap::new(),
    };
    let home = env::home_dir().unwrap_or_default();
    let dir = |var: &str, or: &str| env::var_os(var).map_or_else(|| home.join(or), PathBuf::from);
    let store = env::var_os("AGO_STORE").map_or_else(
        || dir("XDG_DATA_HOME", ".local/share").join("ago"),
        PathBuf::from,
    );
    let cache_base = env::var_os("AGO_CACHE").map_or_else(
        || dir("XDG_CACHE_HOME", ".cache").join("ago"),
        PathBuf::from,
    );
    let cache = cache(&cache_base);

    let mut words = Vec::new();
    let (mut hook, mut when) = (None, None);
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-a" => opts.everywhere = true,
            "-r" => opts.resume = true,
            "-k" => opts.keep = true,
            "--tsv" => opts.tsv = true,
            "-n" => {
                if let Some(n) = args.next().and_then(|n| n.parse().ok()) {
                    opts.limit = Some(n);
                }
            }
            "--kind" => {
                if let Some(ks) = args.next() {
                    opts.kinds.extend(
                        ks.split(',')
                            .map(|k| k.trim().to_ascii_lowercase())
                            .filter(|k| !k.is_empty()),
                    );
                }
            }
            "-t" => when = args.next(),
            "--hook" => hook = args.next(),
            "-h" | "--help" => {
                print!(
                    "{}",
                    USAGE.replace("EXTRACTS", &cache_base.join("current").to_string_lossy())
                );
                return ExitCode::SUCCESS;
            }
            _ => words.push(arg),
        }
    }
    if let Some(spec) = when {
        match parse_window(&spec, SystemTime::now()) {
            Ok((s, u)) => (opts.since, opts.until) = (s, u),
            Err(why) => {
                eprintln!("ago: {why}");
                return ExitCode::FAILURE;
            }
        }
    }
    opts.asking = env::var("AGO_SELF")
        .or_else(|_| env::var("CLAUDE_CODE_SESSION_ID"))
        .or_else(|_| env::var("ANTIGRAVITY_CONVERSATION_ID"))
        .unwrap_or_default();

    let mut extra_cwds = Vec::new();
    let agy_hook = match hook.as_deref() {
        None => false,
        Some("agy") => {
            let mut input = String::new();
            io::stdin().read_to_string(&mut input).ok();
            let b = input.as_bytes();
            let cid = string(member(b, "conversationId"), 128);
            let cwd = Some(string(member(b, "cwd"), WHOLE))
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    members(member(b, "workspacePaths"))
                        .map(|(_, v)| string(v, WHOLE))
                        .find(|p| !p.is_empty())
                })
                .unwrap_or_default();
            if !cwd.is_empty() {
                opts.dir.clone_from(&cwd);
            }
            if !cid.is_empty() {
                opts.asking.clone_from(&cid);
                if !cwd.is_empty() {
                    extra_cwds.push((cid, cwd));
                }
            }
            true
        }
        Some(name) => {
            eprintln!("ago: unknown hook target {name}");
            return ExitCode::FAILURE;
        }
    };

    let claude = dir("CLAUDE_CONFIG_DIR", ".claude").join("projects");
    let mine = store.join(&opts.host).join("claude");
    mirror(&claude, &mine);
    let agy_roots = agy_dirs(&home);
    extra_cwds.extend(mirror_agy(&agy_roots, &store.join(&opts.host).join("agy")));
    let new_cwds = observe_cwds(&store, &mut opts, &extra_cwds);
    if opts.keep {
        return ExitCode::SUCCESS;
    }
    let (sessions, grown) = derive(&store, &cache);
    link_current(&cache_base, &cache);
    opts.root = observe(&store, &mut opts, &sessions, &grown, &new_cwds);

    if agy_hook {
        let out = tail(&sessions, &opts).unwrap_or_default();
        let body = if out.trim().is_empty() {
            "{}\n".into()
        } else {
            format!(
                "{{\"injectSteps\":[{{\"systemMessage\":{{\"systemMessage\":{}}}}}]}}\n",
                quote(&out)
            )
        };
        io::stdout().write_all(body.as_bytes()).ok();
        return ExitCode::SUCCESS;
    }

    let at = words.first().and_then(|w| w.strip_prefix('@'));
    let out = match at {
        Some(at) if opts.resume => resume(&sessions, &opts, at, &mine, &claude, &agy_roots),
        _ if opts.resume => Err("which session? ago -r @<id>".into()),
        Some(at) if !at.contains(':') && words.len() > 1 => {
            search(&sessions, &opts, &words[1..], Some(at))
        }
        Some(at) => read(&sessions, &opts, at),
        None if words.is_empty() => tail(&sessions, &opts),
        None => search(&sessions, &opts, &words, None),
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

#[cfg(unix)]
fn link_current(base: &Path, cache: &Path) {
    let Some(name) = cache.file_name() else {
        return;
    };
    fs::create_dir_all(cache).ok();
    let link = base.join("current");
    if fs::read_link(&link).ok().as_deref() == Some(Path::new(name)) {
        return;
    }
    let tmp = base.join(format!(".current.{}", std::process::id()));
    fs::remove_file(&tmp).ok();
    if std::os::unix::fs::symlink(name, &tmp).is_ok() && fs::rename(&tmp, &link).is_err() {
        fs::remove_file(&tmp).ok();
    }
}

#[cfg(not(unix))]
fn link_current(_base: &Path, cache: &Path) {
    fs::create_dir_all(cache).ok();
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

fn agy_dirs(home: &Path) -> Vec<PathBuf> {
    if let Some(dir) = env::var_os("ANTIGRAVITY_APP_DATA_DIR") {
        let p = PathBuf::from(dir);
        return p.is_dir().then_some(p).into_iter().collect();
    }
    ["antigravity-cli", "antigravity", "antigravity-ide"]
        .into_iter()
        .map(|n| home.join(".gemini").join(n))
        .filter(|p| p.is_dir())
        .collect()
}

fn mirror_agy(roots: &[PathBuf], dst: &Path) -> Vec<(String, String)> {
    let (mut cwds, mut found) = (Vec::new(), Vec::new());
    for root in roots {
        if let Ok(bytes) = fs::read(root.join("jetbox_summaries_proto.pb")) {
            cwds.extend(proto::agy_workspaces(&bytes));
        }
        for entry in fs::read_dir(root.join("brain")).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|k| k.is_dir()) {
                continue;
            }
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let logs = entry.path().join(".system_generated").join("logs");
            let Some(src) = [logs.join("transcript_full.jsonl"), logs.join("transcript.jsonl")]
                .into_iter()
                .find(|p| p.is_file())
            else {
                continue;
            };
            if let Ok(meta) = fs::metadata(&src) {
                found.push((src, dst.join(format!("{id}.jsonl")), meta));
            }
        }
    }
    let grown = each(&found, |(src, dst, meta)| grow(src, dst, meta));
    for (why, (src, _, _)) in grown
        .iter()
        .zip(&found)
        .filter_map(|(r, f)| Some((r.as_ref().err()?, f)))
    {
        eprintln!("ago: {}: {why}", src.display());
    }
    cwds
}

fn observe_cwds(
    store: &Path,
    opts: &mut Options,
    discovered: &[(String, String)],
) -> Vec<String> {
    for entry in fs::read_dir(store).into_iter().flatten().flatten() {
        let host = entry.file_name().to_string_lossy().into_owned();
        for line in fs::read_to_string(entry.path().join("cwds"))
            .unwrap_or_default()
            .lines()
        {
            if let Some((id, cwd)) = line.split_once('\t') {
                opts.cwds.insert((host.clone(), id.into()), cwd.into());
            }
        }
    }
    let (mut new_lines, mut new_dirs) = (String::new(), Vec::new());
    for (id, cwd) in discovered.iter().filter(|(i, c)| !i.is_empty() && !c.is_empty()) {
        let key = (opts.host.clone(), id.clone());
        if opts.cwds.get(&key).map(String::as_str) != Some(cwd.as_str()) {
            writeln!(new_lines, "{id}\t{cwd}").ok();
            opts.cwds.insert(key, cwd.clone());
            if !new_dirs.contains(cwd) {
                new_dirs.push(cwd.clone());
            }
        }
    }
    if !new_lines.is_empty() {
        let mine = store.join(&opts.host).join("cwds");
        if let Err(why) = fs::create_dir_all(mine.parent().unwrap_or(&mine))
            .and_then(|()| File::options().append(true).create(true).open(&mine))
            .and_then(|mut out| out.write_all(new_lines.as_bytes()))
        {
            eprintln!("ago: {}: {why}", mine.display());
        }
    }
    new_dirs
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
            let mut comps = within.iter();
            let host = comps.next()?.to_string_lossy().into_owned();
            let second = comps.next();
            let harness = if comps.next().is_some() {
                second?.to_string_lossy().into_owned()
            } else {
                String::new()
            };
            Some(Session {
                name: raw.file_stem()?.to_string_lossy().into_owned(),
                host,
                harness,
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
    extra_dirs: &[String],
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
    for d in extra_dirs {
        if !d.is_empty() && !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    for (s, _) in sessions
        .iter()
        .zip(grown)
        .filter(|(s, grown)| s.host == opts.host && (first || **grown))
    {
        let cwd = s.load(opts).cwd;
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

    fn want_kind(&self, kind: &[u8]) -> bool {
        self.kinds.is_empty() || self.kinds.iter().any(|k| k.as_bytes() == kind)
    }

    fn count(&self, default: usize) -> usize {
        match self.limit {
            None => default,
            Some(0) => usize::MAX,
            Some(n) => n,
        }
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
    let more = scan(BufReader::new(raw), read);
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
                off,
                when,
                kind,
                text,
            })
        })
}

fn scan(mut raw: impl BufRead, start: u64) -> Vec<u8> {
    let (mut out, mut record, mut off) = (String::new(), Vec::new(), start);
    loop {
        record.clear();
        match raw.read_until(b'\n', &mut record) {
            Ok(n) if record.ends_with(b"\n") => off += n as u64,
            _ => return out.into_bytes(),
        }
        let said = events(&record);
        for (kind, text) in &said.events {
            if start == 0 && out.is_empty() && !said.cwd.is_empty() {
                writeln!(out, "{off}\t{}\tcwd\t{}", said.when, said.cwd).ok();
            }
            writeln!(out, "{off}\t{}\t{kind}\t{text}", said.when).ok();
        }
    }
}

#[derive(Default)]
struct Said {
    when: String,
    cwd: String,
    events: Vec<(String, String)>,
}

impl Said {
    fn add(&mut self, kind: &str, text: &str) {
        let text = text.replace('\r', "");
        let text = text.trim();
        if !text.is_empty() {
            self.events.push((kind.into(), text.replace('\n', "\x0b")));
        }
    }
}

fn unquote(v: &[u8]) -> String {
    let s = string(v, WHOLE);
    if is_string(s.as_bytes()) {
        string(s.as_bytes(), WHOLE)
    } else {
        s
    }
}

fn is_ago_output(text: &str) -> bool {
    text.trim_start().starts_with(MARK)
        || text
            .split_once("\nCommand output:\n")
            .is_some_and(|(_, out)| out.trim_start().starts_with(MARK))
}

fn add_tool(said: &mut Said, name: &str, input: &[u8], double_encoded: bool) {
    let decode = |v: &[u8]| if double_encoded { unquote(v) } else { string(v, WHOLE) };
    let arg = |keys: &[&str]| keys.iter().map(|k| decode(member(input, k))).find(|a| !a.is_empty());
    if WRITES.contains(&name)
        && let Some(path) = arg(&WRITE_PATHS)
    {
        said.add("edit", &path);
    } else if !arg(&["command", "CommandLine"]).is_some_and(|c| runs_ago(&c)) {
        let arg = arg(&ARGS).unwrap_or_else(|| String::from_utf8_lossy(input).into_owned());
        said.add("tool", &format!("{name} {arg}"));
    }
}

fn events(record: &[u8]) -> Said {
    let mut said = Said::default();
    let (mut kind, mut text, mut role, mut subtype, mut message) =
        (String::new(), &b""[..], &b""[..], &b""[..], &b""[..]);
    let (mut source, mut content, mut tool_calls, mut error) =
        (&b""[..], &b""[..], &b""[..], &b""[..]);
    let (mut skip, mut side) = (false, false);
    for (key, v) in members(record) {
        match key {
            b"time" | b"timestamp" | b"created_at" => {
                said.when = string(v, 64).split_whitespace().collect()
            }
            b"cwd" => said.cwd = string(v, WHOLE),
            b"kind" => kind = string(v, 64).split_whitespace().collect(),
            b"text" => text = v,
            b"type" => role = v,
            b"subtype" => subtype = v,
            b"message" => message = v,
            b"source" => source = v,
            b"content" => content = v,
            b"tool_calls" => tool_calls = v,
            b"error" => error = v,
            b"isMeta" | b"isCompactSummary" => skip |= v == b"true",
            b"isSidechain" => side = v == b"true",
            _ => {}
        }
    }
    if !kind.is_empty() {
        said.add(&kind, &string(text, WHOLE));
        return said;
    }
    match role {
        b"\"USER_INPUT\"" => {
            let raw = string(content, WHOLE);
            let inner = raw
                .split_once("<USER_REQUEST>")
                .and_then(|(_, r)| r.split_once("</USER_REQUEST>"))
                .map_or(raw.as_str(), |(b, _)| b);
            said.add("user", inner);
            return said;
        }
        b"\"SYSTEM_MESSAGE\"" => {
            if source == b"\"SYSTEM\""
                && let raw = string(content, WHOLE)
                && let Some((_, msg)) = raw.split_once("[Message] ")
                && !msg.contains("sender=system")
                && let Some((_, body)) = msg.split_once("content=")
            {
                said.add("task", body.split_once("</SYSTEM_MESSAGE>").map_or(body, |(b, _)| b));
            }
            return said;
        }
        b"\"PLANNER_RESPONSE\"" => {
            said.add("agent", &string(content, WHOLE));
            for (_, call) in members(tool_calls) {
                let name = string(member(call, "name"), 64);
                if !name.is_empty() {
                    add_tool(&mut said, &name, member(call, "args"), true);
                }
            }
            return said;
        }
        b"\"GENERIC\"" => {
            let raw = string(content, WHOLE);
            let mut body = raw.as_str();
            while let Some(rest) = body
                .strip_prefix("Created At: ")
                .or_else(|| body.strip_prefix("Completed At: "))
                .and_then(|s| s.split_once('\n').map(|(_, r)| r))
            {
                body = rest;
            }
            if !is_ago_output(body) {
                said.add("out", body);
            }
            said.add("out", &string(error, WHOLE));
            return said;
        }
        b"\"CHECKPOINT\"" => {
            said.add("compact", "compacted: what came before left the context");
            return said;
        }
        _ => {}
    }
    let who = match role {
        b"\"assistant\"" => "agent",
        b"\"user\"" if side => "task",
        b"\"user\"" => "user",
        b"\"system\"" if subtype == b"\"compact_boundary\"" => {
            said.add("compact", "compacted: what came before left the context");
            return said;
        }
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
            said.add(who, &text);
        }
    };
    let content = member(message, "content");
    if content.starts_with(b"\"") {
        speak(&mut said, string(content, WHOLE));
    }
    for (_, block) in members(content) {
        match member(block, "type") {
            b"\"text\"" => speak(&mut said, string(member(block, "text"), WHOLE)),
            b"\"tool_use\"" => {
                let (name, input) = (string(member(block, "name"), 64), member(block, "input"));
                add_tool(&mut said, &name, input, false);
            }
            b"\"tool_result\"" => {
                let content = member(block, "content");
                let mut text = string(content, WHOLE);
                for (_, part) in members(content) {
                    text += &string(member(part, "text"), WHOLE);
                }
                if !is_ago_output(&text) {
                    said.add("out", &text);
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
    fn load(&self, opts: &Options) -> Extract<'_> {
        let data = fs::read(&self.ext).unwrap_or_default();
        let (mut cwd, mut edits) = (String::new(), Vec::new());
        for line in lines(&data) {
            let text = || String::from_utf8_lossy(line.text).into_owned();
            match line.kind {
                b"cwd" => cwd = text(),
                b"edit" if !edits.contains(&text()) => edits.push(text()),
                _ => {}
            }
        }
        if cwd.is_empty()
            && let Some(known) = opts.cwds.get(&(self.host.clone(), self.name.clone()))
        {
            cwd.clone_from(known);
        }
        Extract {
            session: self,
            data,
            cwd,
            edits,
        }
    }

    fn asking(&self, opts: &Options) -> bool {
        !opts.asking.is_empty() && self.name == opts.asking
    }

    fn in_window(&self, opts: &Options) -> bool {
        opts.since.is_none_or(|s| self.end >= s) && opts.until.is_none_or(|u| self.end < u)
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
        let harness = if self.session.harness.is_empty() {
            String::new()
        } else {
            format!("{} · ", self.session.harness)
        };
        format!("@{}  {harness}{} · {dir}", self.session.id(sessions), self.age(opts))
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
    rank: usize,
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
    session: &'a Session,
    lines: usize,
    holds: Vec<usize>,
    hits: Vec<Hit>,
}

fn tsv_line(out: &mut String, id: &str, line: &Line) {
    writeln!(
        out,
        "{id}\t{}\t{}\t{}\t{}",
        line.n,
        String::from_utf8_lossy(line.when),
        String::from_utf8_lossy(line.kind),
        String::from_utf8_lossy(line.text)
    )
    .ok();
}

fn search(
    sessions: &[Session],
    opts: &Options,
    words: &[String],
    target: Option<&str>,
) -> Result<String, String> {
    let terms: Vec<Vec<u8>> = words
        .iter()
        .take(64)
        .map(|w| w.to_ascii_lowercase().into_bytes())
        .collect();
    let one = target.map(|id| named(sessions, id)).transpose()?;
    let scope: Vec<&Session> = one.map_or_else(
        || sessions.iter().filter(|s| s.in_window(opts)).collect(),
        |s| vec![s],
    );
    let found: Vec<Found> = each(&scope, |&s| {
        let extract = s.load(opts);
        let upto = if s.asking(opts) {
            lines(&extract.data)
                .filter(|l| l.kind == b"compact")
                .last()
                .map_or(0, |l| l.n)
        } else {
            usize::MAX
        };
        if upto == 0 || (one.is_none() && !extract.here(opts)) {
            return None;
        }
        let (mut count, mut holds, mut hits, mut low) =
            (0, vec![0usize; terms.len()], Vec::new(), Vec::new());
        for line in lines(&extract.data)
            .take_while(|l| l.n < upto)
            .filter(|l| l.kind != b"cwd" && opts.want_kind(l.kind))
        {
            count += 1;
            low.clear();
            low.extend(line.text.iter().map(u8::to_ascii_lowercase));
            let mut mask = 0u64;
            for (i, term) in terms.iter().enumerate() {
                if find(&low, term).is_some() {
                    mask |= 1 << i;
                    holds[i] += 1;
                }
            }
            if mask != 0 {
                hits.push(Hit {
                    n: line.n,
                    mask,
                    rank: rank(&String::from_utf8_lossy(line.kind)),
                });
            }
        }
        Some(Found {
            session: s,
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
                f.hits.iter().any(|h| h.rank < 3),
                f,
            )
        })
        .collect();
    if got.is_empty() {
        return Err(match one {
            Some(s) => format!("@{} does not say {}", s.id(sessions), words.join(" or ")),
            None => format!("no session here says {}", words.join(" or ")),
        });
    }
    got.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(b.2.session.end.cmp(&a.2.session.end))
    });
    let default = if opts.tsv { usize::MAX } else { 5 };
    let shown = &got[..opts.count(default).min(got.len())];
    let per_session = if one.is_some() {
        opts.count(if opts.tsv { usize::MAX } else { 20 })
    } else if opts.tsv {
        usize::MAX
    } else {
        3
    };

    let blocks = each(shown, |(_, _, f)| {
        let mut best: Vec<&Hit> = f.hits.iter().collect();
        best.sort_by(|a, b| {
            weight(b.mask)
                .total_cmp(&weight(a.mask))
                .then(a.rank.cmp(&b.rank))
                .then(a.n.cmp(&b.n))
        });
        best.truncate(per_session);
        let keep: HashSet<usize> = best.iter().map(|h| h.n).collect();
        let extract = f.session.load(opts);
        let sid = f.session.id(sessions);
        let mut out = if opts.tsv {
            String::new()
        } else if one.is_some() {
            format!(
                "{MARK} {} of {} lines in {}\n",
                keep.len(),
                f.hits.len(),
                extract.head(sessions, opts)
            )
        } else {
            format!("{}\n", extract.head(sessions, opts))
        };
        for line in lines(&extract.data).filter(|l| keep.contains(&l.n)) {
            if opts.tsv {
                tsv_line(&mut out, sid, &line);
                continue;
            }
            let text = String::from_utf8_lossy(line.text);
            let low = text.to_ascii_lowercase();
            let at = terms
                .iter()
                .filter_map(|t| find(low.as_bytes(), t))
                .min()
                .unwrap_or(0);
            let from = (at.saturating_sub(80)..=text.len())
                .find(|&from| text.is_char_boundary(from))
                .unwrap_or(0);
            let lead = if from > 0 { "…" } else { "" };
            writeln!(
                out,
                "  :{} {}  {lead}{}",
                line.n,
                String::from_utf8_lossy(line.kind),
                flat(&text[from..], 240)
            )
            .ok();
        }
        out
    });

    let mut out = if opts.tsv || one.is_some() {
        String::new()
    } else {
        format!(
            "{MARK} {} of {} sessions that say {}\n",
            shown.len(),
            got.len(),
            words.join(", ")
        )
    };
    out.extend(blocks);
    Ok(out)
}

fn tail(sessions: &[Session], opts: &Options) -> Result<String, String> {
    let mut newest: Vec<&Session> = sessions.iter().filter(|s| s.in_window(opts)).collect();
    newest.sort_by_key(|s| std::cmp::Reverse(s.end));
    let limit = opts.count(if opts.tsv { usize::MAX } else { 5 });
    let mut picked = Vec::new();
    for s in newest {
        if picked.len() == limit {
            break;
        }
        let extract = s.load(opts);
        if s.asking(opts) || !extract.here(opts) {
            continue;
        }
        if !opts.kinds.is_empty() {
            let ns: Vec<usize> = lines(&extract.data)
                .filter(|l| l.kind != b"cwd" && opts.want_kind(l.kind))
                .map(|l| l.n)
                .collect();
            if !ns.is_empty() {
                picked.push((extract, ns, String::new(), String::new(), String::new()));
            }
        } else if opts.tsv {
            picked.push((extract, Vec::new(), String::new(), String::new(), String::new()));
        } else {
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
                picked.push((extract, Vec::new(), asked, last, said));
            }
        }
    }
    if picked.is_empty() {
        return Ok(String::new());
    }
    if opts.tsv {
        let mut out = String::new();
        for (extract, ns, ..) in &picked {
            let s = extract.session;
            let sid = s.id(sessions);
            if opts.kinds.is_empty() {
                let root = opts.repo(&s.host, &extract.cwd).map_or("", |r| r.root.as_str());
                writeln!(
                    out,
                    "{sid}\t{}\t{}\t{}\t{root}\t{}\t{}",
                    s.host,
                    s.harness,
                    fmt_iso(s.end),
                    extract.cwd,
                    s.ext.display()
                )
                .ok();
            } else {
                let set: HashSet<usize> = ns.iter().copied().collect();
                for line in lines(&extract.data).filter(|l| set.contains(&l.n)) {
                    tsv_line(&mut out, sid, &line);
                }
            }
        }
        return Ok(out);
    }
    let heads = each(&picked, |(extract, ..)| extract.head(sessions, opts));
    let mut out = if opts.kinds.is_empty() {
        format!(
            "{MARK} the last sessions here, newest first: the first and last thing asked (>) and the last reply (<). \
             `ago <words>` searches every session here (-a: everywhere), `ago @id` outlines one, `ago @id:N` reads line N whole, `ago -h` tells the rest.\n"
        )
    } else {
        format!("{MARK} {} sessions with {}\n", picked.len(), opts.kinds.join(", "))
    };
    for ((extract, ns, asked, last, said), head) in picked.iter().zip(heads) {
        writeln!(out, "{head}").ok();
        if !opts.kinds.is_empty() {
            let set: HashSet<usize> = ns.iter().rev().take(5).copied().collect();
            for line in lines(&extract.data).filter(|l| set.contains(&l.n)) {
                writeln!(
                    out,
                    "  :{} {}  {}",
                    line.n,
                    String::from_utf8_lossy(line.kind),
                    flat(&String::from_utf8_lossy(line.text), 240)
                )
                .ok();
            }
        } else {
            writeln!(out, "  > {asked}").ok();
            if last != asked {
                writeln!(out, "  > {last}").ok();
            }
            if !said.is_empty() {
                writeln!(out, "  < {said}").ok();
            }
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
    agy_roots: &[PathBuf],
) -> Result<String, String> {
    let session = named(sessions, id)?;
    let cwd = session.load(opts).cwd;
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

    if session.harness == "agy" {
        if session.host != opts.host
            || !agy_roots.iter().any(|r| r.join("brain").join(&session.name).is_dir())
        {
            let sid = session.id(sessions);
            return Err(format!(
                "{}:@{sid} is an agy session from another machine; read it with `ago @{sid}`",
                session.host
            ));
        }
        let mut run = Command::new("agy");
        run.current_dir(&dir).arg("--resume").arg(&session.name);
        return Err(format!("agy: {}", replace(run)));
    }

    let own = session
        .raw
        .strip_prefix(mine)
        .ok()
        .map(|within| claude.join(within))
        .filter(|path| path.is_file());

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
    let extract = session.load(opts);
    let sid = session.id(sessions);
    let mut out = if opts.tsv {
        String::new()
    } else {
        format!("{MARK} {}\n", extract.head(sessions, opts))
    };
    let show = |out: &mut String, line: &Line, max: usize| {
        writeln!(
            out,
            "  :{} {}  {}",
            line.n,
            String::from_utf8_lossy(line.kind),
            flat(&String::from_utf8_lossy(line.text), max)
        )
        .ok();
    };
    let whole = |out: &mut String, line: &Line| {
        if opts.tsv {
            tsv_line(out, sid, line);
        } else {
            writeln!(
                out,
                "  :{} {} {}\n{}",
                line.n,
                String::from_utf8_lossy(line.kind),
                String::from_utf8_lossy(line.when),
                String::from_utf8_lossy(line.text).replace('\x0b', "\n")
            )
            .ok();
        }
    };
    if want.is_empty() {
        if opts.tsv || !opts.kinds.is_empty() {
            for line in lines(&extract.data).filter(|l| l.kind != b"cwd" && opts.want_kind(l.kind))
            {
                if opts.tsv {
                    tsv_line(&mut out, sid, &line);
                } else {
                    show(&mut out, &line, 240);
                }
            }
            return Ok(out);
        }
        for line in lines(&extract.data).filter(|l| matches!(l.kind, b"user" | b"task")) {
            show(&mut out, &line, 200);
        }
        if let Some(line) = lines(&extract.data).filter(|l| l.kind == b"agent").last() {
            show(&mut out, &line, 600);
        }
        return Ok(out);
    }
    if let Some((a, b)) = want.split_once("..") {
        let lo = if a.is_empty() { 1 } else { a.parse().map_err(|_| format!("{a} is not a line number"))? };
        let hi = if b.is_empty() { usize::MAX } else { b.parse().map_err(|_| format!("{b} is not a line number"))? };
        let mut found = false;
        for line in lines(&extract.data)
            .skip_while(|l| l.n < lo)
            .take_while(|l| l.n <= hi)
            .filter(|l| opts.want_kind(l.kind))
        {
            found = true;
            whole(&mut out, &line);
        }
        return if found { Ok(out) } else { Err(format!("{sid} has no lines in {want}")) };
    }
    let want: usize = want
        .parse()
        .map_err(|_| format!("{want} is not a line number"))?;
    let mut found = false;
    for line in lines(&extract.data)
        .skip_while(|l| l.n + 2 < want)
        .take_while(|l| l.n <= want + 2)
    {
        if line.n == want {
            found = true;
            whole(&mut out, &line);
        } else if !opts.tsv {
            show(&mut out, &line, 160);
        }
    }
    if found { Ok(out) } else { Err(format!("{sid} has no line {want}")) }
}

fn parse_window(
    spec: &str,
    now: SystemTime,
) -> Result<(Option<SystemTime>, Option<SystemTime>), String> {
    match spec.split_once("..") {
        Some((a, b)) => Ok((parse_bound(a, now, false)?, parse_bound(b, now, true)?)),
        None => Ok((parse_bound(spec, now, false)?, None)),
    }
}

fn parse_bound(spec: &str, now: SystemTime, end: bool) -> Result<Option<SystemTime>, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let mult = match s.as_bytes().last() {
        Some(b'm') => Some(60u64),
        Some(b'h') => Some(3600),
        Some(b'd') => Some(86_400),
        Some(b'w') => Some(604_800),
        _ => None,
    };
    if let Some(m) = mult
        && let Ok(n) = s[..s.len() - 1].parse::<u64>()
    {
        return Ok(Some(
            now.checked_sub(Duration::from_secs(n.saturating_mul(m)))
                .unwrap_or(UNIX_EPOCH),
        ));
    }
    let p: Vec<i64> = s
        .split('-')
        .map(|x| x.parse::<i64>().map_err(|_| format!("bad time: {s}")))
        .collect::<Result<_, _>>()?;
    let days = match *p.as_slice() {
        [y] => days_from_civil(y + i64::from(end), 1, 1),
        [y, m @ 1..=12] if end => days_from_civil(y + i64::from(m == 12), if m == 12 { 1 } else { m as u32 + 1 }, 1),
        [y, m @ 1..=12] => days_from_civil(y, m as u32, 1),
        [y, m @ 1..=12, d @ 1..=31] => days_from_civil(y, m as u32, d as u32) + i64::from(end),
        _ => return Err(format!("bad time: {s}")),
    };
    Ok(Some(
        UNIX_EPOCH + Duration::from_secs(u64::try_from(days.saturating_mul(86_400)).unwrap_or(0)),
    ))
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let (m, d) = (u64::from(m), u64::from(d));
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + (yoe * 365 + yoe / 4 - yoe / 100 + doy) as i64 - 719_468
}

fn fmt_iso(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe as i64 + era * 400 + i64::from(m <= 2);
    let r = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", r / 3600, (r % 3600) / 60, r % 60)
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
    let mut out = String::new();
    for word in text.split_whitespace() {
        if out.len() > max {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    cut(&out, max)
}

#[cfg(test)]
mod tests;
