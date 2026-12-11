//! Taking a command's options out of its arguments

/// `name` and the value after it, taken out; None (both left) when it is missing or has no value
pub fn opt(args: &mut Vec<String>, name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    if i + 1 >= args.len() {
        return None;
    }
    let v = args.remove(i + 1);
    args.remove(i);
    Some(v)
}

/// `name` and the value after it, taken out; `name` alone at the end is taken out too (None)
pub fn opt_drop(args: &mut Vec<String>, name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.remove(i);
    (i < args.len()).then(|| args.remove(i))
}

/// `name` and the value after it, taken out; an error when the value is missing
pub fn need(args: &mut Vec<String>, name: &str) -> anyhow::Result<Option<String>> {
    let Some(i) = args.iter().position(|a| a == name) else { return Ok(None) };
    anyhow::ensure!(i + 1 < args.len(), "{name} needs a value");
    let v = args.remove(i + 1);
    args.remove(i);
    Ok(Some(v))
}

/// The first `name` taken out: whether it was there
pub fn flag(args: &mut Vec<String>, name: &str) -> bool {
    args.iter().position(|a| a == name).map(|i| args.remove(i)).is_some()
}

/// Every `name` taken out: whether there was one
pub fn flag_all(args: &mut Vec<String>, name: &str) -> bool {
    let n = args.len();
    args.retain(|a| a != name);
    args.len() != n
}
