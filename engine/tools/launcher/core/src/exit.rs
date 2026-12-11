//! A command's failure with the exit status it gives (x86sim ctl; other anyhow errors exit 1)
#[derive(Debug)]
pub struct Exit(pub i32, pub String);

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Exit {}

/// An error that exits with `code`
pub fn fail(code: i32, msg: impl Into<String>) -> anyhow::Error {
    Exit(code, msg.into()).into()
}

/// The exit status of an error: its [`Exit`]'s, else 1
pub fn code(e: &anyhow::Error) -> i32 {
    e.downcast_ref::<Exit>().map_or(1, |x| x.0)
}

/// Parses a command line with clap for a caller in this process: help and usage errors as an [`Exit`] (0 / 2)
pub fn parse<T: clap::Parser>(prog: &str, args: &[String]) -> anyhow::Result<T> {
    T::try_parse_from(std::iter::once(prog).chain(args.iter().map(String::as_str))).map_err(|e| fail(if e.use_stderr() { 2 } else { 0 }, e.render().to_string().trim_end()))
}

/// A tool's result as its exit status: an error is printed (an [`Exit`] with status 0, help, to stdout)
pub fn report(r: anyhow::Result<i32>) -> i32 {
    r.unwrap_or_else(|e| {
        let c = code(&e);
        let m = format!("{e:#}");
        if c == 0 {
            println!("{e}");
        } else if !m.is_empty() {
            // an empty one: the message was printed already
            eprintln!("{m}");
        }
        c
    })
}
