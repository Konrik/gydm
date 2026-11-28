//! HTTP-клиент: rustls, системный прокси (или свой из настроек), без общего таймаута —
//! таймауты на ответ и на каждое чтение ставит движок.

use std::time::Duration;

use crate::settings::Settings;

pub const USER_AGENT: &str = concat!("gydm/", env!("CARGO_PKG_VERSION"));

pub fn client(settings: &Settings) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(60))
        .tcp_keepalive(Duration::from_secs(30));
    let p = settings.proxy.trim();
    if p.eq_ignore_ascii_case("none") || p.eq_ignore_ascii_case("нет") {
        b = b.no_proxy();
    } else if !p.is_empty() {
        match reqwest::Proxy::all(p) {
            Ok(proxy) => b = b.proxy(proxy),
            Err(e) => tracing::warn!("прокси «{p}» не подходит: {e}"),
        }
    }
    b.build().unwrap_or_else(|e| {
        tracing::error!("HTTP-клиент с настройками не собрался: {e}");
        reqwest::Client::new()
    })
}
