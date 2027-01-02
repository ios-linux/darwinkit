//! Paths as strings, joined and normalized as Xcode's settings expect (POSIX rules: `join(a, "/abs")` is "/abs",
//! `join(a, "")` ends in "/", normpath keeps "//" at the start), and shell words split and quoted as a POSIX shell
//! reads them. The build's paths end up in the ninja file and the step files, so they are made one way only.

fn is_windows_drive_abs(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
}

fn is_windows_abs(p: &str) -> bool {
    is_windows_drive_abs(p) || p.starts_with(r"\\")
}

fn strip_win_verbatim_str(p: &str) -> std::borrow::Cow<'_, str> {
    if let Some(unc) = p
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| p.strip_prefix(r"\\?\unc\"))
        .or_else(|| p.strip_prefix("//?/UNC/"))
        .or_else(|| p.strip_prefix("//?/unc/"))
    {
        std::borrow::Cow::Owned(format!("//{unc}"))
    } else if let Some(rest) = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix("//?/")) {
        std::borrow::Cow::Borrowed(rest)
    } else {
        std::borrow::Cow::Borrowed(p)
    }
}

pub fn join(a: &str, b: &str) -> String {
    if b.starts_with('/') || is_windows_abs(b) || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') || a.ends_with('\\') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

pub fn normpath(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let stripped = strip_win_verbatim_str(p);
    let owned = if cfg!(windows) || is_windows_abs(&stripped) || stripped.starts_with("//") {
        std::borrow::Cow::Owned(stripped.replace('\\', "/"))
    } else {
        stripped
    };
    let p = owned.as_ref();
    let (lead, rest) = if is_windows_drive_abs(p) {
        (&p[..3], &p[3..])
    } else if p.starts_with("//") && !p.starts_with("///") {
        ("//", &p[2..])
    } else if p.starts_with('/') {
        ("/", &p[1..])
    } else {
        ("", p)
    };
    let mut out: Vec<&str> = vec![];
    for c in rest.split('/') {
        match c {
            "" | "." => {}
            ".." if !(lead.is_empty() && out.is_empty()) && out.last() != Some(&"..") => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    let s = format!("{lead}{}", out.join("/"));
    if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

pub fn abspath(p: &str) -> String {
    #[cfg(windows)]
    let owned = p.replace('\\', "/");
    #[cfg(windows)]
    let p = owned.as_str();
    if p.starts_with('/') || is_windows_abs(p) {
        normpath(p)
    } else {
        let cwd = std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        #[cfg(windows)]
        let cwd = cwd.replace('\\', "/");
        normpath(&join(&cwd, p))
    }
}

/// os.path.relpath
pub fn relpath(p: &str, start: &str) -> String {
    let (p, s) = (abspath(p), abspath(start));
    let pc: Vec<&str> = p.split('/').filter(|c| !c.is_empty()).collect();
    let sc: Vec<&str> = s.split('/').filter(|c| !c.is_empty()).collect();
    let n = pc.iter().zip(&sc).take_while(|(a, b)| a == b).count();
    let parts: Vec<&str> = std::iter::repeat_n("..", sc.len() - n).chain(pc[n..].iter().copied()).collect();
    if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

pub fn dirname(p: &str) -> &str {
    let head = &p[..p.rfind(['/', '\\']).map_or(0, |i| i + 1)];
    if head.len() == 3 && is_windows_drive_abs(head) {
        head
    } else if !head.is_empty() && head.bytes().any(|c| c != b'/' && c != b'\\') {
        let trimmed = head.trim_end_matches(['/', '\\']);
        if trimmed.len() == 2 && trimmed.as_bytes()[0].is_ascii_alphabetic() && trimmed.as_bytes()[1] == b':' {
            &head[..3]
        } else {
            trimmed
        }
    } else {
        head
    }
}

pub fn basename(p: &str) -> &str {
    &p[p.rfind(['/', '\\']).map_or(0, |i| i + 1)..]
}

/// (root, ext): ext from the last dot of the file name, unless the name is only dots before it
pub fn splitext(p: &str) -> (&str, &str) {
    let sep = p.rfind(['/', '\\']).map_or(0, |i| i + 1);
    match p.rfind('.') {
        Some(dot) if dot > sep && p[sep..dot].bytes().any(|c| c != b'.') => (&p[..dot], &p[dot..]),
        _ => (p, ""),
    }
}

/// A word the shell reads back as itself
pub fn quote(s: &str) -> String {
    if s.is_empty() {
        "''".into()
    } else if s.bytes().all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c)) {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

pub fn quote_all<S: AsRef<str>>(args: &[S]) -> String {
    args.iter().map(|a| quote(a.as_ref())).collect::<Vec<_>>().join(" ")
}

fn token_starts_win_drive_before_backslash(cur: &str) -> bool {
    let b = cur.as_bytes();
    if b.len() < 2 || b[b.len() - 1] != b':' || !b[b.len() - 2].is_ascii_alphabetic() {
        return false;
    }
    let prefix = &cur[..b.len() - 2];
    prefix.is_empty()
        || prefix.ends_with('=')
        || matches!(prefix, "-I" | "-L" | "-F" | "-o" | "-isystem" | "-iquote")
}

fn token_allows_unc_start(cur: Option<&str>) -> bool {
    match cur {
        None => true,
        Some(p) => {
            p.is_empty()
                || p.ends_with('=')
                || matches!(p, "-I" | "-L" | "-F" | "-o" | "-isystem" | "-iquote")
        }
    }
}

fn is_posix_shell_escape_target(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '\\' | '$' | '`' | ';' | '&' | '|' | '<' | '>' | '(' | ')' | '*' | '?' | '[' | ']' | '#'
        )
}

/// Shell words (quotes and backslashes as a POSIX shell; preserves Windows path backslashes such as
/// `C:\Users\dev\Headers`, `\\server\share\dir`, and `..\include\foo.h`; no comments); None on an
/// open quote or a non-Windows trailing backslash.
pub fn split(s: &str) -> Option<Vec<String>> {
    let mut out = vec![];
    let mut cur: Option<String> = None;
    let mut in_win_path = false;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                out.extend(cur.take());
                in_win_path = false;
            }
            '\\' => {
                if !in_win_path {
                    if cur.as_deref().is_some_and(token_starts_win_drive_before_backslash)
                        || (token_allows_unc_start(cur.as_deref()) && it.peek() == Some(&'\\'))
                    {
                        in_win_path = true;
                    }
                }
                if in_win_path {
                    cur.get_or_insert_default().push('\\');
                } else if let Some(&next) = it.peek() {
                    if is_posix_shell_escape_target(next) {
                        let _ = it.next();
                        cur.get_or_insert_default().push(next);
                    } else {
                        // Relative Windows path separator (e.g. `..\include\foo.h` or `src\foo.c`).
                        cur.get_or_insert_default().push('\\');
                    }
                } else {
                    return None;
                }
            }
            '\'' => {
                let w = cur.get_or_insert_default();
                loop {
                    match it.next()? {
                        '\'' => break,
                        c => w.push(c),
                    }
                }
            }
            '"' => {
                let w = cur.get_or_insert_default();
                loop {
                    match it.next()? {
                        '"' => break,
                        '\\' => match it.next()? {
                            c @ ('"' | '\\') => w.push(c),
                            c => {
                                w.push('\\');
                                w.push(c);
                            }
                        },
                        c => w.push(c),
                    }
                }
            }
            c => cur.get_or_insert_default().push(c),
        }
    }
    out.extend(cur);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(join("a", ""), "a/");
        assert_eq!(join("a/", "b"), "a/b");
        assert_eq!(join("a", "/b"), "/b");
        assert_eq!(normpath("/a//b/./c/../d/"), "/a/b/d");
        assert_eq!(normpath("//a/../b"), "//b");
        assert_eq!(normpath("///a"), "/a");
        assert_eq!(normpath("../a/../.."), "../..");
        assert_eq!(normpath("/.."), "/");
        assert_eq!(normpath("a/.."), ".");
        assert_eq!((dirname("/a/b/"), dirname("/a"), dirname("a"), dirname("//")), ("/a/b", "/", "", "//"));
        assert_eq!(dirname("a//b"), "a");
        assert_eq!((basename("/a/b.c"), basename("/a/")), ("b.c", ""));
        assert_eq!(splitext("/a/b.tar.gz"), ("/a/b.tar", ".gz"));
        assert_eq!(splitext("/a.b/c"), ("/a.b/c", ""));
        assert_eq!(splitext(".hidden"), (".hidden", ""));
        assert_eq!(splitext("..x.y"), ("..x", ".y"));
        assert_eq!(splitext("a."), ("a", "."));
    }

    #[test]
    fn shell_words() {
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a-b/c.d:e"), "a-b/c.d:e");
        assert_eq!(quote("it's"), "'it'\"'\"'s'");
        assert_eq!(quote("$(X)"), "'$(X)'");
        let w = |s: &str| split(s).unwrap();
        assert_eq!(w(r#" a "b c" 'd e'f g\ h "\$x \" \\" '' "#), ["a", "b c", "d ef", "g h", "\\$x \" \\", ""]);
        assert_eq!(w("COCOAPODS=1 #x"), ["COCOAPODS=1", "#x"]);
        assert_eq!(w("'RCT=1' \"A=\\\"q\\\"\""), ["RCT=1", "A=\"q\""]);
        assert!(split("'open").is_none());
        assert!(split("a\\").is_none());
    }

    #[test]
    fn windows_backslashes_and_verbatim_paths_preserved() {
        let w = |s: &str| split(s).unwrap();
        assert_eq!(
            w(r"C:\Users\dev\MyApp\Headers D:\SDKs\iOS.sdk"),
            [r"C:\Users\dev\MyApp\Headers", r"D:\SDKs\iOS.sdk"]
        );
        // Trailing backslash on Windows drive path must not return None or swallow the separator space.
        assert_eq!(
            w(r"C:\Users\dev\ D:\other\"),
            [r"C:\Users\dev\", r"D:\other\"]
        );
        assert_eq!(
            w(r"-IC:\Users\dev\Headers --sdk=D:\dk\iOS.sdk"),
            [r"-IC:\Users\dev\Headers", r"--sdk=D:\dk\iOS.sdk"]
        );
        assert_eq!(
            w(r"\\server\share\Headers \\?\C:\Users\dev\App\"),
            [r"\\server\share\Headers", r"\\?\C:\Users\dev\App\"]
        );
        assert_eq!(
            w(r"..\include\foo.h src\bar.c"),
            [r"..\include\foo.h", r"src\bar.c"]
        );
        assert_eq!(
            w(r#""C:\Program Files\My App\Headers" -DFOO=1"#),
            [r"C:\Program Files\My App\Headers", "-DFOO=1"]
        );

        assert_eq!(join(r"C:\Users\dev\", "Headers"), r"C:\Users\dev\Headers");
        assert_eq!(join("a", r"C:\b"), r"C:\b");
        assert_eq!(join("a", r"\\server\share\b"), r"\\server\share\b");
        assert_eq!(normpath(r"C:\Users\dev\..\app\"), "C:/Users/app");
        assert_eq!(normpath(r"\\?\C:\Users\dev\app"), "C:/Users/dev/app");
        assert_eq!(normpath(r"\\?\UNC\server\share\a\..\b"), "//server/share/b");
        assert_eq!(dirname(r"C:\Users\dev\file.h"), r"C:\Users\dev");
        assert_eq!(dirname(r"C:\Users\dev\"), r"C:\Users\dev");
        assert_eq!(dirname(r"C:\file.h"), r"C:\");
        assert_eq!(basename(r"C:\Users\dev\file.h"), "file.h");
        assert_eq!(splitext(r"C:\a.b\c"), (r"C:\a.b\c", ""));
        assert_eq!(splitext(r"C:\a\b.tar.gz"), (r"C:\a\b.tar", ".gz"));
    }
}
