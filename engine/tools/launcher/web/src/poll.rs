//! GET a path now and every `ms` (not while the tab is hidden), again at once when the path changes or on `reload()`
use dioxus::prelude::*;
use serde::de::DeserializeOwned;

pub struct Poll<T: 'static> {
    pub data: Signal<Option<T>>,
    kick: Signal<u64>,
}

impl<T> Clone for Poll<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Poll<T> {}

impl<T: Clone + 'static> Poll<T> {
    pub fn reload(&self) {
        let mut k = self.kick;
        *k.write() += 1;
    }
    pub fn get(&self) -> Option<T> {
        self.data.read().clone()
    }
    pub fn set(&self, v: T) {
        let mut d = self.data;
        d.set(Some(v));
    }
}

pub fn use_poll<T: DeserializeOwned + PartialEq + Clone + 'static>(path: impl Fn() -> Option<String> + 'static, ms: u32) -> Poll<T> {
    let mut data = use_signal(|| None::<T>);
    let kick = use_signal(|| 0u64);
    let path = use_hook(move || std::rc::Rc::new(path));
    use_future(move || {
        let path = path.clone();
        async move {
            let mut last_path: Option<Option<String>> = None;
            let mut last_kick = u64::MAX;
            let mut waited = 0u32;
            loop {
                let p = path();
                let changed = last_path.as_ref() != Some(&p);
                if changed && last_path.is_some() {
                    data.set(None);
                }
                let hidden = crate::api::window().document().map(|d| d.hidden()).unwrap_or(false);
                if changed || *kick.peek() != last_kick || (waited >= ms && !hidden) {
                    last_path = Some(p.clone());
                    last_kick = *kick.peek();
                    waited = 0;
                    if let Some(p) = p {
                        // a failed read keeps the last answer (the next tick tries again)
                        if let Ok(v) = crate::api::get::<T>(&p).await {
                            if data.peek().as_ref() != Some(&v) {
                                data.set(Some(v));
                            }
                        }
                    }
                }
                gloo_timers::future::TimeoutFuture::new(50).await;
                waited += 50;
            }
        }
    });
    Poll { data, kick }
}
