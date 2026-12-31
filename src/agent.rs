// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The HTTP client that connections are made with.

use std::path::Path;
use std::sync::Arc;

use ureq::config::RedirectAuthHeaders;
use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig, parse_pem};
use ureq::{Agent, Proxy, ProxyProtocol};

use crate::error::{Code, Error, without_login};
use crate::options::Net;

/// How many connections without a request are kept for the next one.
const IDLE_CONNECTIONS: usize = 64;

/// Where systems keep the certificates they trust, all in one file. Windows has no such file, and
/// anybody could put one at these places there.
#[cfg(windows)]
const SYSTEM_CERTIFICATES: [&str; 0] = [];
#[cfg(not(windows))]
const SYSTEM_CERTIFICATES: [&str; 5] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

pub fn certificates(file: &Path) -> Option<Vec<Certificate<'static>>> {
    let pem = std::fs::read(file).ok()?;
    let items = parse_pem(&pem).filter_map(|item| match item {
        Ok(PemItem::Certificate(c)) => Some(c),
        _ => None,
    });
    Some(items.collect())
}

fn system_certificates() -> RootCerts {
    let named = std::env::var("SSL_CERT_FILE").ok();
    let files = named.iter().map(String::as_str).chain(SYSTEM_CERTIFICATES);
    let found = files
        .filter_map(|file| certificates(file.as_ref()))
        .find(|c| !c.is_empty());
    match found {
        // Windows checks servers itself: its store holds only some of the authorities it trusts,
        // and it fetches others when a server needs them.
        None if cfg!(windows) => RootCerts::PlatformVerifier,
        found => RootCerts::Specific(Arc::new(found.unwrap_or_default())),
    }
}

/// Whether the proxy is one that can be spoken to: SOCKS is not built in.
pub fn usable(proxy: &Proxy) -> bool {
    matches!(proxy.protocol(), ProxyProtocol::Http | ProxyProtocol::Https)
}

/// The proxy for addresses that start with `scheme`.
fn proxy(net: &Net, scheme: &str) -> Result<Option<Proxy>, Error> {
    let own = match scheme {
        "https" => &net.https_proxy,
        _ => &net.http_proxy,
    };
    let address = if own.is_empty() { &net.all_proxy } else { own };
    if address.is_empty() {
        return Ok(None);
    }
    let bad = || {
        let message = format!("cannot use the proxy \"{}\"", without_login(address));
        Error::new(Code::Network, message)
    };
    let plain = Proxy::new(address).ok().filter(usable).ok_or_else(bad)?;
    let mut proxy = Proxy::builder(plain.protocol())
        .host(plain.host())
        .port(plain.port());
    if let Some(name) = plain.username() {
        proxy = proxy.username(name);
    }
    if let Some(password) = plain.password() {
        proxy = proxy.password(password);
    }
    for host in net.no_proxy.split(',') {
        proxy = proxy.no_proxy(host.trim());
    }
    proxy.build().map(Some).map_err(|_| bad())
}

pub fn build(net: &Net, scheme: &str) -> Result<Agent, Error> {
    // rustls discourages ring because it has no key exchange that withstands a quantum
    // computer. Files that anybody may fetch need none, and the providers that have one take
    // more tools to build, or processors newer than a library can ask for.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let certificates = match &net.ca_certificate {
        Some(file) => RootCerts::Specific(Arc::new(certificates(file).unwrap_or_default())),
        None => system_certificates(),
    };
    let tls = TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(provider))
        .disable_verification(!net.check_certificate)
        .root_certs(certificates)
        .build();
    let config = Agent::config_builder()
        .tls_config(tls)
        .proxy(proxy(net, scheme)?)
        .http_status_as_error(false)
        .redirect_auth_headers(RedirectAuthHeaders::SameHost)
        .user_agent(net.user_agent.as_str())
        // A part of a compressed file is of no use, and a file is stored as it is named.
        .accept_encoding("identity")
        .timeout_resolve(Some(net.connect_timeout))
        .timeout_connect(Some(net.connect_timeout))
        .timeout_recv_response(Some(net.timeout))
        .timeout_per_read(Some(net.timeout))
        .timeout_per_write(Some(net.timeout))
        .max_idle_connections(IDLE_CONNECTIONS)
        .max_idle_connections_per_host(IDLE_CONNECTIONS)
        .build();
    Ok(Agent::new_with_config(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Options;

    #[test]
    fn a_bad_proxy_is_named_without_its_password() {
        let mut net = Options::default().net;
        net.http_proxy.clear();
        for (address, name) in [
            ("socks5://me:secret@127.0.0.1:1", "socks5://127.0.0.1:1"),
            ("http://me:sec ret@127.0.0.1:1", "http://127.0.0.1:1"),
            ("me:sec@ret @127.0.0.1:1", "127.0.0.1:1"),
            ("ftp://127.0.0.1:1", "ftp://127.0.0.1:1"),
        ] {
            net.all_proxy = address.into();
            let message = proxy(&net, "http").unwrap_err().message;
            assert_eq!(message, format!("cannot use the proxy \"{name}\""));
        }
    }
}
