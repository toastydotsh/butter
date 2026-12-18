//! HTTPS for syncing with hosts.

use std::io;
use std::time::Duration;

use butter_core::sync::transport::{Body, MinRate, Request, Response, Transport};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// Sends requests with ureq over rustls, trusting the operating system's
/// certificates and preferring post-quantum key exchange. Redirects are returned, never followed, and statuses of 400
/// and up are responses, not errors, so the host's error body can be read.
#[derive(Clone)]
pub struct Https {
    agent: ureq::Agent,
}

impl Https {
    /// A client for one remote. Plain HTTP, allowed only to this machine,
    /// never goes through a proxy from the environment.
    pub fn new(plain_http: bool) -> Self {
        // aws-lc-rs prefers the post-quantum hybrid key exchange
        // X25519MLKEM768, so recorded traffic can't be decrypted later by a
        // quantum computer. Installing fails only if it's already installed.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let mut config = ureq::Agent::config_builder();
        if plain_http {
            config = config.proxy(None);
        }
        let agent = config
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .timeout_resolve(Some(Duration::from_secs(30)))
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_send_request(Some(Duration::from_secs(60)))
            // A large push can take the host a while to check and store.
            .timeout_recv_response(Some(Duration::from_secs(600)))
            // A host that stops sending or receiving mid-transfer; one that
            // only slows down fails the least rate bodies are held to.
            .timeout_per_read(Some(Duration::from_secs(120)))
            .timeout_per_write(Some(Duration::from_secs(120)))
            .tls_config(tls)
            .build()
            .new_agent();
        Https { agent }
    }
}

impl Transport for Https {
    fn send(&self, request: Request) -> io::Result<Response> {
        if request.also.is_empty() {
            return self.send_one(request.method, &request.url, &request.headers, request.body);
        }
        // The copies go out at once, each on a thread and a connection of
        // its own, while this thread sends the first.
        let copy_body = |body: &Body| match body {
            Body::Empty => Ok(Body::Empty),
            Body::Bytes(bytes) => Ok(Body::Bytes(bytes.clone())),
            Body::Reader(_) => Err(io::Error::other("a streamed request has no copies")),
        };
        let mut copies = Vec::new();
        for headers in request.also {
            let (https, url, body) = (self.clone(), request.url.clone(), copy_body(&request.body)?);
            copies.push(std::thread::spawn(move || {
                https.send_one(request.method, &url, &headers, body)
            }));
        }
        let mut first =
            self.send_one(request.method, &request.url, &request.headers, request.body)?;
        first.others = copies
            .into_iter()
            .map(|copy| {
                copy.join()
                    .unwrap_or_else(|_| Err(io::Error::other("a request's thread stopped")))
            })
            .collect();
        Ok(first)
    }
}

impl Https {
    fn send_one(
        &self,
        method: &'static str,
        url: &str,
        headers: &[(&'static str, String)],
        body: Body,
    ) -> io::Result<Response> {
        let to_io = |err: ureq::Error| io::Error::other(err.to_string());
        let mut builder = ureq::http::Request::builder().method(method).uri(url);
        for (name, value) in headers {
            builder = builder.header(*name, value);
        }
        let response = match body {
            Body::Empty => {
                let request = builder.body(()).map_err(io::Error::other)?;
                self.agent.run(request).map_err(to_io)?
            }
            Body::Bytes(bytes) => {
                let request = builder.body(bytes).map_err(io::Error::other)?;
                self.agent.run(request).map_err(to_io)?
            }
            Body::Reader(reader) => {
                let request = builder
                    .body(ureq::SendBody::from_owned_reader(MinRate::sending(reader)))
                    .map_err(io::Error::other)?;
                self.agent.run(request).map_err(to_io)?
            }
        };
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let content_type = header("content-type")
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let encoded = header("content-encoding").is_some_and(|value| value != "identity");
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter(|(name, _)| {
                name.as_str().starts_with("butter-") || name.as_str() == "server-timing"
            })
            .filter_map(|(name, value)| {
                Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
            })
            .collect();
        Ok(Response {
            status,
            content_type,
            encoded,
            headers,
            body: Box::new(MinRate::receiving(response.into_body().into_reader())),
            others: Vec::new(),
        })
    }
}
