//! x86sim ctl simenv: a device's test environment in one command (core simenv.rs) on $X86SIM_DEVICE. Exit 0: every
//! setting applied; 1: one failed (the others still ran); 2: a bad argument or file.
use anyhow::Result;
use clap::Parser;
use x86sim_core::exit::fail;
use x86sim_core::simenv::{self, Bar, Langs, Loc, Privacy, Spec, Switch};

#[derive(Parser)]
struct Args {
    /// show: the settings now
    #[arg(value_parser = ["show"])]
    show: Option<String>,
    /// settings from a JSON or TOML file (the keys of the flags below, languages a list, status_bar a table,
    /// location [lat, lon] / "clear" / {"scenario": NAME}, privacy [{action, service, bundle_id}]); flags win
    #[arg(long, short)]
    file: Option<String>,
    /// light|dark
    #[arg(long)]
    appearance: Option<String>,
    /// large, extra-large, accessibility-medium, ...
    #[arg(long)]
    content_size: Option<String>,
    #[arg(long)]
    increase_contrast: Option<String>,
    #[arg(long)]
    reduce_motion: Option<String>,
    #[arg(long)]
    reduce_transparency: Option<String>,
    /// fr-CA,en
    #[arg(long, alias = "languages")]
    language: Option<String>,
    /// fr_CA
    #[arg(long)]
    locale: Option<String>,
    /// Europe/Paris or host
    #[arg(long, alias = "time-zone")]
    timezone: Option<String>,
    /// KEY=VALUE[,...] (time, dataNetwork, wifiMode, wifiBars, cellularMode, cellularBars, operatorName, batteryState,
    /// batteryLevel), or clear
    #[arg(long)]
    status_bar: Vec<String>,
    /// LAT,LON | clear | "scenario:City Run"
    #[arg(long, allow_hyphen_values = true)]
    location: Option<String>,
    /// SERVICE=BUNDLEID
    #[arg(long)]
    grant: Vec<String>,
    /// SERVICE=BUNDLEID
    #[arg(long)]
    revoke: Vec<String>,
    /// SERVICE[=BUNDLEID]
    #[arg(long)]
    reset_privacy: Vec<String>,
    #[arg(long)]
    keychain_reset: bool,
    #[arg(long, hide = true)]
    clock: Option<String>,
    /// restart a running device when a time zone or language changed
    #[arg(long)]
    restart: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

pub fn main(argv: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim env", argv);
    let dev = std::env::var("X86SIM_DEVICE").map(std::path::PathBuf::from).ok().filter(|d| d.is_dir()).ok_or_else(|| fail(2, "x86sim env: no device (x86sim env PHONE ...)"))?;
    let print = |text: String, json: String| println!("{}", if a.json { json } else { text });
    if a.show.is_some() {
        let s = simenv::show(&dev);
        let text: Vec<String> = s
            .settings
            .iter()
            .map(|(k, v)| {
                let t = match v {
                    simenv::Shown::Text(t) => t.clone(),
                    simenv::Shown::Error { error } => format!("error: {error}"),
                };
                format!("{k}:\n  {}", t.replace('\n', "\n  "))
            })
            .collect();
        print(text.join("\n"), serde_json::to_string_pretty(&s)?);
        return Ok(0);
    }
    let spec = spec_of(&a).map_err(|e| fail(2, format!("x86sim env: {e:#}")))?;
    let steps = simenv::plan(&spec).map_err(|e| fail(2, format!("x86sim env: {e}")))?;
    let summary = if a.dry_run { simenv::dry_run(&dev, &steps) } else { simenv::apply(&dev, &steps, a.restart) };
    print(summary.to_string().trim_end().to_string(), serde_json::to_string_pretty(&summary)?);
    Ok(if summary.ok { 0 } else { 1 })
}

/// The settings: the flags over the file's
fn spec_of(a: &Args) -> Result<Spec> {
    let mut bar = serde_json::Map::new();
    let mut clear_bar = false;
    for v in &a.status_bar {
        if v == "clear" {
            clear_bar = true;
        }
        for kv in v.split(',').filter(|x| !x.trim().is_empty() && v != "clear") {
            let (k, x) = kv.split_once('=').ok_or_else(|| anyhow::anyhow!("--status-bar {kv}: KEY=VALUE"))?;
            bar.insert(k.trim().into(), x.trim().into());
        }
    }
    let location = match a.location.as_deref() {
        None => None,
        Some("clear") => Some(Loc::Clear("clear".into())),
        Some(v) => Some(match v.strip_prefix("scenario:") {
            Some(s) => Loc::Scenario { scenario: s.into() },
            None => match v.split(',').map(|x| x.trim().parse::<f64>()).collect::<Vec<_>>()[..] {
                [Ok(lat), Ok(lon)] => Loc::Point([lat, lon]),
                _ => anyhow::bail!("--location {v}: LAT,LON, clear or scenario:NAME"),
            },
        }),
    };
    let privacy = |action: &str, v: &Vec<String>| -> Vec<Privacy> {
        v.iter()
            .map(|s| {
                let (svc, bid) = s.split_once('=').unwrap_or((s, ""));
                Privacy { action: action.into(), service: svc.trim().into(), bundle_id: Some(bid.trim().to_string()).filter(|b| !b.is_empty()) }
            })
            .collect()
    };
    let switch = |v: &Option<String>| v.clone().map(Switch::Text);
    let flags = Spec {
        appearance: a.appearance.clone(),
        content_size: a.content_size.clone(),
        increase_contrast: switch(&a.increase_contrast),
        reduce_motion: switch(&a.reduce_motion),
        reduce_transparency: switch(&a.reduce_transparency),
        languages: a.language.clone().map(Langs::Text),
        locale: a.locale.clone(),
        timezone: a.timezone.clone(),
        status_bar: if clear_bar { Some(Bar::Clear("clear".into())) } else { Some(bar).filter(|b| !b.is_empty()).map(|b| Bar::Fields(b.into_iter().collect())) },
        location,
        privacy: [privacy("grant", &a.grant), privacy("revoke", &a.revoke), privacy("reset", &a.reset_privacy)].concat(),
        keychain_reset: a.keychain_reset,
        clock: a.clock.clone().map(Into::into),
    };
    a.file.as_deref().map_or(Ok(Spec::default()), Spec::load)?.merge(flags)
}
