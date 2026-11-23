//! 出网客户端构造：区分「连自己服务器」与「第三方」两类。
//!
//! reqwest 默认会跟随系统 / 环境变量代理（`HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY`）。
//! 用户开着 Clash / v2rayN 时，这些变量常被写成 `http://127.0.0.1:10808`（多是 SOCKS 口），
//! 而我们自己的域名（国内 IP）经它转发时 TLS 握手直接失败——表现为「在线功能全挂，
//! 报错却看不出跟代理有关」。
//!
//! 因此约定：
//! - **连自己服务器**（登录 / 更新 / 市场 / 平台模型）的客户端一律**直连**，忽略系统 / 环境代理；
//! - **第三方**（用户自配的 AI 服务、天气等）保持 reqwest 默认——跟随系统代理，
//!   它们在外网、可能恰恰需要代理才能访问。

/// 「连自己服务器」的客户端构造器：强制直连，不走系统 / 环境代理。
pub fn direct() -> reqwest::ClientBuilder {
    reqwest::Client::builder().no_proxy()
}

pub const OFFLINE_ERROR: &str =
    "OFFLINE: 无云模式已关闭在线请求，可在设置 → 功能中显式开启";

/// 公网请求的统一开关；每次读取最新配置，运行时开启后无需重启。
pub fn ensure_online() -> Result<(), String> {
    if crate::config::load().online_enabled {
        Ok(())
    } else {
        Err(OFFLINE_ERROR.to_string())
    }
}

/// 只放行本机回环地址，不把其他局域网地址误认为本地服务。
pub fn is_loopback_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

pub fn ensure_url_allowed(raw: &str) -> Result<(), String> {
    if is_loopback_url(raw) {
        Ok(())
    } else {
        ensure_online()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_urls_are_recognized_precisely() {
        for url in [
            "http://localhost:3000/v1",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:8080/health",
        ] {
            assert!(is_loopback_url(url), "{url}");
            assert!(ensure_url_allowed(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn public_and_lookalike_hosts_are_not_loopback() {
        for url in [
            "https://example.com/api",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://192.168.1.20:3000",
            "not a url",
        ] {
            assert!(!is_loopback_url(url), "{url}");
        }
    }
}
