//! x86sim serve: watch and drive x86Sim's phones from a browser (x86sim_core::share). `x86sim serve` runs it.
use serde_json::Value;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use x86sim_core::share::{self, Kind, Options, Role};

const USAGE: &str = "usage: x86sim serve [run] [--listen ADDR:PORT] [--tailscale | --funnel] [--cloudflared [--cf-tunnel NAME --cf-host HOST]]
                    [--ts-port 443|8443|10000] [--ttl 2h] [--require-token] [--new-tokens] [--phone NAME] [--open] [--bg]
       x86sim serve status | stop [tailscale|funnel|cloudflared]
       x86sim serve link [--phone NAME] [--control] [--ttl 1h]
       x86sim serve link --agent [--devices [--phone NAME]] [--ttl 1d] [--label NAME]
       x86sim serve rotate
       x86sim open [devices | versions | aot | settings | setup | develop | DEVICE]

Serves every phone to a browser: a dashboard (live thumbnails, start / stop, share links) and each phone's screen
(H.264 through WebCodecs, else JPEG) with touch, multi-touch, keyboard, paste and the hardware buttons.
  --listen      default 127.0.0.1:7380 (0.0.0.0:7380 for the LAN: plain HTTP, browsers there get the JPEG stream)
  --tailscale   HTTPS on your tailnet only (tailscale serve); --funnel: the same, public (tailscale funnel)
  --cloudflared a public https://*.trycloudflare.com quick tunnel; with --cf-tunnel/--cf-host a named tunnel you set up
  --ttl         the printed links stop working after this (s, m, h, d)
  --cf-access-team TEAM --cf-access-aud AUD --cf-access-email ME@...
                the owner signs in through Cloudflare Access in front of a named tunnel (no token needed)
  --bg          run in the background (stop with `x86sim serve stop`)
All local and remote clients authenticate with a token (the printed `?t=` link sets an HttpOnly session cookie for the
browser, CLI tools send `Authorization: Bearer` from the 0600 runtime state file; Tailscale Serve / Cloudflare Access
can sign in the owner unless `--require-token` is set); view links (--view in `link`) only watch.
MCP for AI agents elsewhere is at <address>/mcp (Streamable HTTP) with `Authorization: Bearer <token>`: the main control
token or an agent link's (`link --agent`, revocable, at most 30 days), which act on this machine as you do; or a
devices-only agent link's (`link --agent --devices [--phone NAME]`): the device tools only. MCP clients that sign in
(claude.ai, ChatGPT) use OAuth: add <address>/mcp and approve them in the hub. `rotate` makes new main tokens.";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// `redact`: the server's own output when it goes to a file (serve.log): tokens cut short (x86sim serve status prints them)
fn print_urls(st: &share::State, phone: Option<&str>, redact: bool) {
    let r = |v: Vec<(String, String, String)>| -> Vec<(String, String, String)> { v.into_iter().map(|(k, re, u)| (k, re, if redact { share::redact(&u) } else { u })).collect() };
    let ctl = r(share::share_urls(st, Role::Control, phone));
    let view = r(share::share_urls(st, Role::View, phone));
    println!("x86sim serve: pid {}, listening on {}", st.pid, st.listen);
    for t in &st.tunnels {
        match t.state.as_str() {
            "up" => println!("  {} tunnel up ({}): {}", t.kind.name(), t.reach, t.url.as_deref().unwrap_or("")),
            s => println!("  {} tunnel {s}: {}", t.kind.name(), t.error.as_deref().unwrap_or("")),
        }
    }
    println!("control (watch and drive):");
    for (k, _, u) in &ctl {
        println!("  {k:12} {u}");
    }
    println!("view only:");
    for (k, _, u) in &view {
        println!("  {k:12} {u}");
    }
    println!("MCP for agents (Authorization: Bearer <the control token>, or x86sim serve link --agent):");
    for (k, _, u) in share::mcp_urls(st) {
        println!("  {k:12} {u}");
    }
    if let Some(e) = st.expires {
        println!("tokens expire in {} min", e.saturating_sub(share::now_s()) / 60);
    }
    // a QR code of the first remote control link (a phone's camera opens it)
    if let Some((_, _, u)) = ctl.iter().find(|(k, _, _)| k != "local" && !redact) {
        if let Some(q) = share::qr_text(u) {
            println!("{q}");
        }
    }
}

/// The local control link in the default browser
fn open_local(st: &share::State, phone: Option<&str>) {
    if let Some((_, _, u)) = share::share_urls(st, Role::Control, phone).into_iter().find(|(k, _, _)| k == "local") {
        let _ = std::process::Command::new("xdg-open").arg(u).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
    }
}

/// A link's URLs from the server's answer, one a line
fn print_link_urls(v: &Value) {
    for u in v["urls"].as_array().into_iter().flatten() {
        println!("{:12} {}", u["kind"].as_str().unwrap_or(""), u["url"].as_str().unwrap_or(""));
    }
}

/// The value, or the error printed and exit 1
fn or_exit<T>(r: anyhow::Result<T>) -> T {
    r.unwrap_or_else(|e| {
        eprintln!("x86sim serve: {e:#}");
        std::process::exit(1)
    })
}

pub fn main(args: Vec<String>) {
    // printing into a closed pipe (`| head`) ends quietly; the server itself ignores SIGPIPE (run)
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    // x86sim open: the hub in an app window (share/app.rs), started first when it is not running; the app menu entry
    // (install-desktop / uninstall-desktop: AppRun's commands)
    if args.first().map(String::as_str) == Some("open") {
        let what = args.get(1).map(String::as_str).unwrap_or("");
        let route = match what {
            "" | "devices" | "home" => String::new(),
            "versions" | "ios" => "versions".into(),
            "aot" | "pretranslate" | "pre-translate" => "aot".into(),
            "settings" | "setup" | "develop" => what.into(),
            "add" => String::new(),
            d => match x86sim_core::instance::find(d) {
                Some(i) => format!("phone/{}", share::server::pct_encode(&i.id)),
                None => {
                    eprintln!("x86sim open: no page or device {d:?}");
                    std::process::exit(2)
                }
            },
        };
        match share::app::open(&route) {
            Ok(m) => println!("x86sim: {m}"),
            Err(e) => {
                eprintln!("x86sim open: {e:#}");
                std::process::exit(1)
            }
        }
        return;
    }
    if let Some(r) = args.first().and_then(|a| x86sim_core::desktop::command(a)) {
        match r {
            Ok(s) => println!("x86sim: {s}"),
            Err(e) => {
                eprintln!("x86sim: {e:#}");
                std::process::exit(1)
            }
        }
        return;
    }
    let mut opts = Options::default();
    let (mut bg, mut open, mut phone, mut sub, mut role, mut link_ttl) = (false, false, None::<String>, None::<String>, Role::View, 3600u64);
    let mut stop_what = None;
    let mut new_tokens = false;
    let (mut agent, mut label, mut devices) = (false, String::new(), false);
    let mut i = 0;
    let need = |i: usize| -> String {
        args.get(i + 1).cloned().unwrap_or_else(|| {
            eprintln!("{USAGE}");
            std::process::exit(2)
        })
    };
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "run" | "status" | "stop" | "link" | "rotate" if sub.is_none() => sub = Some(a.to_string()),
            "tailscale" | "funnel" | "cloudflared" if sub.as_deref() == Some("stop") => stop_what = Kind::parse(a),
            "--listen" | "-l" => {
                let mut l = need(i);
                if l.starts_with('[') {
                    if !l.contains("]:") {
                        l = format!("{l}:{}", share::DEFAULT_PORT);
                    }
                } else if l.matches(':').count() > 1 {
                    // Bare IPv6 address without brackets
                    l = format!("[{l}]:{}", share::DEFAULT_PORT);
                } else if !l.contains(':') {
                    l = format!("{l}:{}", share::DEFAULT_PORT);
                } else if l.starts_with(':') {
                    l = format!("0.0.0.0{l}");
                }
                opts.listen = l;
                i += 1;
            }
            "--port" => {
                let raw = need(i);
                let p: u16 = raw.parse().ok().filter(|&p| p >= 1).unwrap_or_else(|| {
                    eprintln!("x86sim serve: invalid --port {raw:?} (expected 1..=65535)");
                    std::process::exit(2)
                });
                let host = if let Some(idx) = opts.listen.rfind("]:") {
                    opts.listen[..=idx].to_string()
                } else {
                    opts.listen.rsplit_once(':').map(|(h, _)| h.to_string()).unwrap_or_else(|| "127.0.0.1".into())
                };
                opts.listen = format!("{host}:{p}");
                i += 1;
            }
            "--tailscale" => opts.tunnels.push(Kind::Tailscale),
            "--funnel" => opts.tunnels.push(Kind::Funnel),
            "--cloudflared" => opts.tunnels.push(Kind::Cloudflared),
            "--cf-tunnel" => {
                opts.cf_named.get_or_insert_with(Default::default).name = need(i);
                i += 1;
            }
            "--cf-host" => {
                opts.cf_named.get_or_insert_with(Default::default).hostname = need(i);
                i += 1;
            }
            "--ts-port" => {
                let raw = need(i);
                let p: u16 = raw.parse().ok().filter(|&p| p >= 1).unwrap_or_else(|| {
                    eprintln!("x86sim serve: invalid --ts-port {raw:?} (expected 443, 8443, or 10000)");
                    std::process::exit(2)
                });
                opts.ts_port = Some(p);
                i += 1;
            }
            "--ttl" => {
                let raw = need(i);
                let t = share::parse_duration(&raw).unwrap_or_else(|| {
                    eprintln!("x86sim serve: invalid --ttl {raw:?} (expected positive duration like 30m, 2h, 1d)");
                    std::process::exit(2)
                });
                opts.ttl_s = Some(t);
                link_ttl = t;
                i += 1;
            }
            "--require-token" => opts.require_token = true,
            // Defer removing persisted tokens until argument parsing succeeds and the server actually starts.
            "--new-tokens" => new_tokens = true,
            "--phone" => {
                phone = Some(need(i));
                i += 1;
            }
            "--control" => role = Role::Control,
            "--view" => role = Role::View,
            "--agent" => agent = true,
            "--devices" => devices = true,
            "--cf-access-team" | "--cf-access-aud" | "--cf-access-email" => {
                let v = need(i);
                let c = opts.cf_access.get_or_insert_with(Default::default);
                match a {
                    "--cf-access-team" => c.team = v,
                    "--cf-access-aud" => c.aud = v,
                    _ => c.emails.push(v),
                }
                i += 1;
            }
            "--label" => {
                label = need(i);
                i += 1;
            }
            "--bg" | "--background" => bg = true,
            "--open" => open = true,
            "-h" | "--help" | "help" => {
                println!("{USAGE}");
                return;
            }
            o => {
                eprintln!("x86sim serve: unknown argument {o}\n{USAGE}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if opts.tunnels.contains(&Kind::Funnel) {
        opts.tunnels.retain(|k| *k != Kind::Tailscale);
    }
    if let Some(n) = &opts.cf_named {
        if n.name.is_empty() || n.hostname.is_empty() {
            eprintln!("x86sim serve: a named cloudflared tunnel needs --cf-tunnel NAME and --cf-host HOST");
            std::process::exit(2);
        }
        if !opts.tunnels.contains(&Kind::Cloudflared) {
            opts.tunnels.push(Kind::Cloudflared);
        }
    }
    let phone_id = phone.as_deref().map(|p| match x86sim_core::instance::find(p) {
        Some(i) => i.id,
        None => {
            eprintln!("x86sim serve: no device {p:?}");
            std::process::exit(2)
        }
    });
    match sub.as_deref() {
        Some("status") => match share::status() {
            Some(st) => print_urls(&st, phone_id.as_deref(), false),
            None => {
                println!("x86sim serve: not running");
                let a = share::tunnel::available();
                println!("  tailscale: {}", a.tailscale_detail);
                println!("  cloudflared: {}", a.cloudflared_detail);
                std::process::exit(1);
            }
        },
        Some("stop") => {
            let r = match stop_what {
                Some(k) => share::status()
                    .ok_or_else(|| anyhow::anyhow!("not running"))
                    .and_then(|st| share::api(&st, "POST", "/api/tunnel", Some(serde_json::json!({"kind": k.name(), "on": false}))))
                    .map(|_| true),
                None => share::stop(),
            };
            println!("x86sim serve: {}", if or_exit(r) { "stopped" } else { "not running" });
        }
        Some("rotate") => {
            let st = or_exit(share::rotate());
            println!("x86sim serve: new main tokens (links kept; what the old ones opened has ended)");
            print_urls(&st, None, false);
        }
        Some("link") if agent => {
            if phone_id.is_some() && !devices {
                eprintln!("x86sim serve: a full agent link is for every device (--devices --phone NAME limits one to a device)");
                std::process::exit(2);
            }
            let v = or_exit(share::agent_link(link_ttl, &label, devices, phone_id.as_deref()));
            let tok = v["token"].as_str().unwrap_or("");
            print_link_urls(&v);
            println!("token        {tok}");
            let what = if devices { "devices only" } else { "every device and tool, as you" };
            println!("agent link (MCP, {what}), expires in {} min; revoke it in the hub's Share (id {})", link_ttl / 60, &tok[..6.min(tok.len())]);
            if let Some(u) = v["urls"][0]["url"].as_str() {
                println!("\nclaude mcp add --transport http x86sim {u} --header \"Authorization: Bearer {tok}\"");
            }
        }
        Some("link") => {
            let v = or_exit(share::link(phone_id.as_deref(), role, link_ttl));
            print_link_urls(&v);
            println!("{} link, expires in {} min", if role == Role::Control { "control" } else { "view-only" }, link_ttl / 60);
        }
        _ if bg || share::status().is_some() => {
            if new_tokens {
                if let Err(e) = std::fs::remove_file(share::tokens_path()) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        eprintln!("x86sim serve: cannot clear saved tokens: {e}");
                        std::process::exit(1);
                    }
                }
            }
            let st = or_exit(share::start(&opts));
            print_urls(&st, phone_id.as_deref(), false);
            if open {
                open_local(&st, phone_id.as_deref());
            }
        }
        _ => {
            if new_tokens {
                if let Err(e) = std::fs::remove_file(share::tokens_path()) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        eprintln!("x86sim serve: cannot clear saved tokens: {e}");
                        std::process::exit(1);
                    }
                }
            }
            run(opts, phone_id, open);
        }
    }
}

/// The server in this process (foreground; `--bg` and the other tools start it with `run` under setsid)
fn run(opts: Options, phone: Option<String>, open: bool) {
    // a busy port moves on to the next one (up to 20 further)
    let (host, port) = opts.listen.rsplit_once(':').map(|(h, p)| {
        let port = p.parse::<u16>().ok().filter(|&n| n >= 1).unwrap_or_else(|| {
            eprintln!("x86sim serve: invalid listen port in {:?}", opts.listen);
            std::process::exit(2)
        });
        (h.to_string(), port)
    }).unwrap_or(("127.0.0.1".into(), share::DEFAULT_PORT));
    let host = host.trim_matches(|c| c == '[' || c == ']').to_string();
    let mut bound = None;
    for p in port..=port.saturating_add(19) {
        if let Ok(l) = std::net::TcpListener::bind((host.as_str(), p)) {
            bound = Some((l, p));
            break;
        }
    }
    let Some((listener, port)) = bound else {
        eprintln!("x86sim serve: cannot listen on {host}:{port}..{}", port.saturating_add(19));
        std::process::exit(1)
    };
    let mut opts = opts;
    opts.listen = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let tunnels = std::mem::take(&mut opts.tunnels);
    let srv = share::server::Server::new(opts, port);
    if let Err(e) = srv.write_state() {
        eprintln!("x86sim serve: failed to write runtime state: {e}");
        std::process::exit(1);
    }
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let s2 = srv.clone();
    std::thread::spawn(move || share::server::run(s2, listener));
    // the hub's upkeep (share/hub/mod.rs): pre-translate runs, a stalled first boot, the update check
    let s3 = srv.clone();
    std::thread::spawn(move || loop {
        s3.hub.tick(&s3);
        std::thread::sleep(std::time::Duration::from_secs(1));
    });
    for k in tunnels {
        srv.add_tunnel(k);
    }
    if let Err(e) = srv.write_state() {
        eprintln!("x86sim serve: failed to update runtime state: {e}");
    }
    let st = srv.state();
    // SAFETY: plain libc call
    let to_file = unsafe { libc::isatty(1) } == 0;
    print_urls(&st, phone.as_deref(), to_file);
    if to_file {
        println!("(tokens cut short here: x86sim serve status prints the full links)");
    }
    let _ = std::io::stdout().flush();
    if open {
        open_local(&st, phone.as_deref());
    }
    let mut n = 0u64;
    while !STOP.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(200));
        n += 1;
        // the state file is how the other tools find us: put it back if something removed it
        if n.is_multiple_of(25) && share::status().is_none() {
            if let Err(e) = srv.write_state() {
                eprintln!("x86sim serve: failed to restore runtime state: {e}");
            }
        }
        if let Some(e) = st.expires {
            if share::now_s() >= e {
                println!("x86sim serve: tokens expired, stopping");
                break;
            }
        }
    }
    srv.shutdown();
    println!("x86sim serve: stopped");
}
