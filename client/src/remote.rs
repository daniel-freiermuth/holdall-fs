use fileserver_core::protocol::{
    Envelope, LONGEST_WAIT, PROTOCOL, PROTOCOL_HEADER, Part, ReadRequest, Reply, Seq, WaitRequest,
};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use std::error::Error;
use std::io::{self, Read};
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// Uncompressed. Real ones have a few MB.
const MAX_REPLY: u64 = 256 * 1024 * 1024;

const TIMEOUT: Duration = Duration::from_secs(60);
/// A connection can break without a sign, e.g. after changing networks. It is
/// given up when nothing we send arrives for `NO_ANSWER`. An unused one is
/// tested after `SILENCE`.
const SILENCE: Duration = Duration::from_secs(10);
const TEST_AGAIN: Duration = Duration::from_secs(3);
const NO_ANSWER: Duration = Duration::from_secs(6);

/// Whoever reads the token on its way can use it. So it's only sent encrypted,
/// or to this machine.
fn is_private(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let this_machine = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    url.scheme() == "https" || (url.scheme() == "http" && this_machine)
}

fn explain(error: &reqwest::Error) -> String {
    let mut cause: Option<&dyn Error> = Some(error);
    while let Some(e) = cause {
        if let Some(e) = e.downcast_ref::<rustls::Error>() {
            return format!("no secure connection to the server: {e}");
        }
        // An `io::Error` doesn't name what it contains as its source.
        let inner = e.downcast_ref::<io::Error>().and_then(io::Error::get_ref);
        cause = inner.map(|e| e as &dyn Error).or_else(|| e.source());
    }
    if error.is_connect() { "offline".into() } else { error.to_string() }
}

/// The server, as reached over HTTP.
pub struct Remote {
    url: String,
    token: String,
    device: u32,
    /// Counts how often the connections were replaced.
    http: Mutex<(u64, Client)>,
}

/// `Client` keeps unused connections and uses them again.
fn new_client(encrypted: bool) -> io::Result<Client> {
    let mut http = Client::builder();
    if !encrypted {
        // Otherwise it fails on machines without any certificates.
        http = http.tls_certs_only([]);
    }
    http.redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .tcp_keepalive(SILENCE)
        .tcp_keepalive_interval(TEST_AGAIN)
        .tcp_keepalive_retries(2)
        .tcp_user_timeout(NO_ANSWER)
        .build()
        .map_err(io::Error::other)
}

impl Remote {
    pub fn new(url: &str, token: &str) -> io::Result<Self> {
        let device = token.split_once(':').and_then(|(number, _)| number.parse().ok());
        let address = Url::parse(url).map_err(io::Error::other)?;
        if !is_private(&address) {
            return Err(io::Error::other("the server's address must start with https://"));
        }
        Ok(Self {
            url: url.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            device: device.ok_or_else(|| io::Error::other("this is not a device token"))?,
            http: Mutex::new((0, new_client(address.scheme() == "https")?)),
        })
    }

    fn client(&self) -> (u64, Client) {
        self.http.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// If one connection breaks, the others probably have too, e.g. after
    /// changing networks. Trying them one by one would take too long.
    fn forget_connections(&self, used: u64) {
        let Ok(new) = new_client(self.url.starts_with("https:")) else { return };
        let mut http = self.http.lock().unwrap_or_else(PoisonError::into_inner);
        if http.0 == used {
            let old = std::mem::replace(&mut *http, (used + 1, new));
            drop(http);
            drop(old);
        }
    }

    pub fn device(&self) -> u32 {
        self.device
    }

    fn post(&self, path: &str, body: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, String> {
        let (used, http) = self.client();
        let failed = |e: reqwest::Error| {
            if !e.is_connect() {
                self.forget_connections(used);
            }
            explain(&e)
        };
        let request = http.post(format!("{}/{path}", self.url)).bearer_auth(&self.token);
        let request = request.header(PROTOCOL_HEADER, PROTOCOL).body(body).timeout(timeout);
        let response = request.send().map_err(failed)?;
        let version = response.headers().get(PROTOCOL_HEADER).and_then(|v| v.to_str().ok()?.parse::<u32>().ok());
        match version {
            Some(PROTOCOL) => {}
            Some(newer) if newer > PROTOCOL => return Err("the server is newer; please update this client".into()),
            Some(_) => return Err("the server is older than this client; please update the server".into()),
            None if matches!(response.status().as_u16(), 502..=504) => {
                return Err("the reverse proxy doesn't reach the server".into());
            }
            None => return Err("this address doesn't answer like a file server".into()),
        }
        match response.status() {
            StatusCode::OK => Ok(response.bytes().map_err(failed)?.into()),
            StatusCode::UNAUTHORIZED => Err("the server doesn't accept this device".into()),
            status => Err(format!("the server answered {status}")),
        }
    }

    pub fn exchange(&self, envelope: &Envelope) -> Result<Reply, String> {
        let body = postcard::to_stdvec(envelope).map_err(|e| e.to_string())?;
        let answer = self.post("exchange", body, TIMEOUT)?;
        let mut bytes = Vec::new();
        let reader = zstd::Decoder::with_buffer(&answer[..]).map_err(|e| e.to_string())?;
        reader.take(MAX_REPLY).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        postcard::from_bytes(&bytes).map_err(|e| e.to_string())
    }

    /// The part still has to be checked.
    pub fn read(&self, request: ReadRequest) -> Result<Part, String> {
        let body = postcard::to_stdvec(&request).map_err(|e| e.to_string())?;
        postcard::from_bytes(&self.post("read", body, TIMEOUT)?).map_err(|e| e.to_string())
    }

    /// Returns the number of the last change, usually once it isn't `known`.
    pub fn wait(&self, known: Seq) -> Result<Seq, String> {
        let body = postcard::to_stdvec(&WaitRequest { known }).map_err(|e| e.to_string())?;
        postcard::from_bytes(&self.post("wait", body, LONGEST_WAIT + NO_ANSWER)?).map_err(|e| e.to_string())
    }
}
