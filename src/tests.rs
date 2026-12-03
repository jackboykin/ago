use std::fs;
use std::time::{Duration, UNIX_EPOCH};

use super::*;

const TRANSCRIPT: [&str; 9] = [
    r#"{"type":"user","timestamp":"T1","cwd":"/r","message":{"content":"fix the clock"}}"#,
    r#"{"type":"user","timestamp":"T1","isMeta":true,"message":{"content":"a caveat the harness wrote"}}"#,
    r#"{"type":"user","timestamp":"T1","message":{"content":"<command-name>/clear</command-name>"}}"#,
    concat!(
        r#"{"message":{"role":"assistant","content":["#,
        r#"{"type":"thinking","thinking":"hm"},"#,
        r#"{"type":"text","text":"Looking.\nA \"quote\", café, 🙂."},"#,
        r#"{"type":"tool_use","name":"Bash","input":{"description":"list","command":"ls {a,b}"}},"#,
        r#"{"type":"tool_use","name":"Edit","input":{"file_path":"/r/a.go","old_string":"]}"}},"#,
        r#"{"type":"tool_use","name":"Bash","input":{"command":"cd /r && ago clock"}}]},"#,
        r#""type":"assistant","timestamp":"T2"}"#
    ),
    concat!(
        r#"{"type":"user","timestamp":"T3","message":{"content":["#,
        r#"{"type":"tool_result","content":"a.go"},"#,
        r#"{"type":"tool_result","content":[{"type":"text","text":"ago · 1 of 1 sessions"}]}]}}"#
    ),
    r#"{"type":"file-history-snapshot","snapshot":{}}"#,
    r#"{"time":"T4","cwd":"/r","kind":"note","text":"the clock is 100 MHz"}"#,
    r#"{"type":"mode","mode":"default"}"#,
    r#"{"type":"system","subtype":"compact_boundary","timestamp":"T5","content":"Conversation compacted"}"#,
];

fn transcript() -> Vec<u8> {
    (TRANSCRIPT.join("\n") + "\n").into_bytes()
}

#[test]
fn extract() {
    let end = |n: usize| TRANSCRIPT[..n].join("\n").len() + 1;
    let (a, b, c, d, e) = (end(1), end(4), end(5), end(7), end(9));
    let want = format!(
        "{a}\tT1\tcwd\t/r\n{a}\tT1\tuser\tfix the clock\n\
         {b}\tT2\tagent\tLooking.\x0bA \"quote\", café, 🙂.\n{b}\tT2\ttool\tBash ls {{a,b}}\n{b}\tT2\tedit\t/r/a.go\n\
         {c}\tT3\tout\ta.go\n{d}\tT4\tnote\tthe clock is 100 MHz\n\
         {e}\tT5\tcompact\tcompacted: what came before left the context\n"
    );
    assert_eq!(String::from_utf8(scan(&transcript()[..], 0)).unwrap(), want);
}

#[test]
fn extend_agrees_with_one_scan() {
    let raw = transcript();
    let dir = env::temp_dir().join(format!("ago-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut s = Session {
        name: "s".into(),
        host: "h".into(),
        raw: dir.join("s.jsonl"),
        ext: dir.join("s.txt"),
        end: UNIX_EPOCH,
    };
    for n in 0..=raw.len() {
        fs::write(&s.raw, &raw[..n]).unwrap();
        s.end = UNIX_EPOCH + Duration::from_secs(n as u64 + 1);
        if n % 5 == 0 {
            let old = fs::read(&s.ext).unwrap_or_default();
            fs::write(&s.ext, &old[..old.len() * 2 / 3]).unwrap();
        }
        extend(&s).unwrap();
    }
    let got = fs::read(&s.ext).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(
        String::from_utf8(got).unwrap(),
        String::from_utf8(scan(&raw[..], 0)).unwrap()
    );
}
