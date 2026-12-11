//! The server's API (share/server.rs, share/hub/mod.rs): a token from the link (`?t=`, kept for this tab and moved into
//! the server's cookie), the X-X86sim header on every request (a page elsewhere can't post here without a preflight).
use serde::de::DeserializeOwned;
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

pub fn window() -> web_sys::Window {
    web_sys::window().expect("window")
}

/// The link's token (`?t=`), moved out of the address bar into this tab's storage
pub fn token() -> String {
    thread_local!(static T: String = {
        let w = window();
        let loc = w.location();
        let search = loc.search().unwrap_or_default();
        let q = web_sys::UrlSearchParams::new_with_str(&search).ok();
        let store = w.session_storage().ok().flatten();
        let t = q.as_ref().and_then(|q| q.get("t"));
        match t {
            Some(t) => {
                if let Some(s) = &store {
                    let _ = s.set_item("x86sim_t", &t);
                }
                if let Some(q) = &q {
                    q.delete("t");
                    let rest: String = q.to_string().into();
                    let url = format!("{}{}{}", loc.pathname().unwrap_or_default(), if rest.is_empty() { String::new() } else { format!("?{rest}") }, loc.hash().unwrap_or_default());
                    let _ = w.history().map(|h| h.replace_state_with_url(&JsValue::NULL, "", Some(&url)));
                }
                t
            }
            None => store.and_then(|s| s.get_item("x86sim_t").ok().flatten()).unwrap_or_default(),
        }
    });
    let t = T.with(|t| t.clone());
    // the screen's scripts (engine.js, pairview.js) put it on their sockets
    let _ = js_sys::Reflect::set(&window(), &"x86simToken".into(), &JsValue::from_str(&t));
    t
}

/// `?phone=` in the address: open that device
pub fn start_phone() -> Option<String> {
    let search = window().location().search().ok()?;
    web_sys::UrlSearchParams::new_with_str(&search).ok()?.get("phone")
}

pub fn with_token(url: &str) -> String {
    let t = token();
    if t.is_empty() {
        url.to_string()
    } else {
        format!("{url}{}t={}", if url.contains('?') { "&" } else { "?" }, enc(&t))
    }
}

pub fn enc(s: &str) -> String {
    String::from(js_sys::encode_uri_component(s))
}

pub fn phone_path(id: &str, what: &str) -> String {
    format!("/api/phones/{}/{what}", enc(id))
}

#[derive(Clone, Debug, PartialEq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// so a request can be a Dioxus action (use_action) whose error the page shows
impl std::error::Error for ApiError {}

fn js_err(e: JsValue) -> ApiError {
    ApiError { status: 0, message: e.as_string().or_else(|| js_sys::Reflect::get(&e, &"message".into()).ok().and_then(|m| m.as_string())).unwrap_or_else(|| "network error".into()) }
}

async fn request(path: &str, body: Option<&Value>) -> Result<Value, ApiError> {
    let init = web_sys::RequestInit::new();
    let headers = web_sys::Headers::new().map_err(js_err)?;
    headers.set("X-X86sim", "1").map_err(js_err)?;
    let t = token();
    if !t.is_empty() {
        headers.set("Authorization", &format!("Bearer {t}")).map_err(js_err)?;
    }
    if let Some(b) = body {
        init.set_method("POST");
        headers.set("Content-Type", "application/json").map_err(js_err)?;
        init.set_body(&JsValue::from_str(&b.to_string()));
    }
    init.set_headers(&headers);
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    let req = web_sys::Request::new_with_str_and_init(path, &init).map_err(js_err)?;
    let resp: web_sys::Response = JsFuture::from(window().fetch_with_request(&req)).await.map_err(js_err)?.unchecked_into();
    let status = resp.status();
    let text = JsFuture::from(resp.text().map_err(js_err)?).await.map_err(js_err)?.as_string().unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !resp.ok() {
        let m = v["error"].as_str().map(String::from).unwrap_or_else(|| resp.status_text());
        return Err(ApiError { status, message: m });
    }
    Ok(v)
}

pub async fn get_json(path: &str) -> Result<Value, ApiError> {
    request(path, None).await
}

pub async fn get<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    let v = request(path, None).await?;
    serde_json::from_value(v).map_err(|e| ApiError { status: 0, message: format!("{path}: {e}") })
}

pub async fn post(path: &str, body: Value) -> Result<Value, ApiError> {
    request(path, Some(&body)).await
}

/// A file to a device (an app to install): the body is the file, its name in the query; `progress` gets 0–1
pub async fn upload(path: &str, file: web_sys::File, progress: impl Fn(f64) + 'static) -> Result<Value, ApiError> {
    use wasm_bindgen::closure::Closure;
    let url = format!("{path}{}name={}", if path.contains('?') { "&" } else { "?" }, enc(&file.name()));
    let x = web_sys::XmlHttpRequest::new().map_err(js_err)?;
    x.open("POST", &url).map_err(js_err)?;
    x.set_request_header("X-X86sim", "1").map_err(js_err)?;
    let t = token();
    if !t.is_empty() {
        x.set_request_header("Authorization", &format!("Bearer {t}")).map_err(js_err)?;
    }
    let on_progress = Closure::<dyn Fn(web_sys::ProgressEvent)>::new(move |e: web_sys::ProgressEvent| {
        if e.length_computable() && e.total() > 0.0 {
            progress(e.loaded() / e.total());
        }
    });
    if let Ok(u) = x.upload() {
        u.set_onprogress(Some(on_progress.as_ref().unchecked_ref()));
    }
    let x2 = x.clone();
    let done = js_sys::Promise::new(&mut |resolve, _reject| {
        let r = resolve.clone();
        let cb = Closure::once_into_js(move || {
            let _ = r.call0(&JsValue::NULL);
        });
        x2.set_onloadend(Some(cb.unchecked_ref()));
    });
    x.send_with_opt_blob(Some(&file)).map_err(js_err)?;
    let _ = JsFuture::from(done).await;
    drop(on_progress);
    let status = x.status().unwrap_or(0);
    let text = x.response_text().ok().flatten().unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        Ok(v)
    } else {
        Err(ApiError { status, message: v["error"].as_str().map(String::from).unwrap_or_else(|| if status == 0 { "upload failed".into() } else { x.status_text().unwrap_or_default() }) })
    }
}

/// Copies text (the async clipboard; plain HTTP from another machine has none: a hidden text area then)
pub async fn copy_text(text: &str) -> bool {
    if JsFuture::from(window().navigator().clipboard().write_text(text)).await.is_ok() {
        return true;
    }
    let doc = window().document().expect("document");
    let Ok(ta) = doc.create_element("textarea") else { return false };
    let ta: web_sys::HtmlTextAreaElement = ta.unchecked_into();
    ta.set_value(text);
    let _ = ta.style().set_property("position", "fixed");
    let _ = ta.style().set_property("left", "-9999px");
    let _ = doc.body().map(|b| b.append_child(&ta));
    ta.select();
    let ok = doc.dyn_ref::<web_sys::HtmlDocument>().map(|d| d.exec_command("copy").unwrap_or(false)).unwrap_or(false);
    ta.remove();
    ok
}

/// A text file the browser saves
pub fn save_text(name: &str, text: &str) {
    let parts = js_sys::Array::of1(&JsValue::from_str(text));
    let bag = web_sys::BlobPropertyBag::new();
    bag.set_type("text/plain");
    let Ok(blob) = web_sys::Blob::new_with_str_sequence_and_options(&parts, &bag) else { return };
    let Ok(url) = web_sys::Url::create_object_url_with_blob(&blob) else { return };
    let doc = window().document().expect("document");
    if let Ok(a) = doc.create_element("a") {
        let a: web_sys::HtmlAnchorElement = a.unchecked_into();
        a.set_href(&url);
        a.set_download(name);
        let _ = doc.body().map(|b| b.append_child(&a));
        a.click();
        a.remove();
    }
    let u = url.clone();
    wasm_bindgen_futures::spawn_local(async move {
        gloo_timers::future::TimeoutFuture::new(10_000).await;
        let _ = web_sys::Url::revoke_object_url(&u);
    });
}

pub fn now_s() -> f64 {
    js_sys::Date::now() / 1000.0
}

pub use x86sim_hubapi::*;
