#[cfg(feature = "test-support")]
use std::{cell::Cell, marker::PhantomData, rc::Rc};

#[cfg(feature = "test-support")]
thread_local! {
    static DIRECT_LOOPBACK_HTTP: Cell<bool> = const { Cell::new(false) };
}

/// Enable direct loopback HTTP for fixtures on the current test thread.
/// Hold the guard for the duration of a current-thread test runtime's work.
#[cfg(feature = "test-support")]
#[must_use]
pub fn direct_loopback_http() -> DirectLoopbackHttp {
    DirectLoopbackHttp {
        previous: DIRECT_LOOPBACK_HTTP.replace(true),
        _thread_bound: PhantomData,
    }
}

#[cfg(feature = "test-support")]
pub struct DirectLoopbackHttp {
    previous: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

#[cfg(feature = "test-support")]
impl Drop for DirectLoopbackHttp {
    fn drop(&mut self) {
        DIRECT_LOOPBACK_HTTP.set(self.previous);
    }
}

pub(super) fn loopback_client_builder(endpoint: &str) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    if should_bypass_proxy(endpoint) {
        builder.no_proxy()
    } else {
        builder
    }
}

pub(super) fn should_bypass_proxy(endpoint: &str) -> bool {
    #[cfg(test)]
    let bypass_proxy = true;
    #[cfg(not(test))]
    let bypass_proxy = DIRECT_LOOPBACK_HTTP.get();

    bypass_proxy
        && reqwest::Url::parse(endpoint).is_ok_and(|url| {
            url.host_str().is_some_and(|host| {
                host == "localhost"
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|address| address.is_loopback())
            })
        })
}
