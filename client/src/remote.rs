use fileserver_core::protocol::{
    Envelope, LONGEST_WAIT, PROTOCOL, PROTOCOL_HEADER, Part, ReadRequest, Reply, Seq, WaitRequest,
};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use std::io::{self, Read};
use std::time::Duration;

/// Uncompressed. Real ones have a few MB.
const MAX_REPLY: u64 = 256 * 1024 * 1024;

const TIMEOUT: Duration = Duration::from_secs(60);
/// A connection can break without a sign, e.g. after changing networks. An
/// unused one is tested after `SILENCE`, and given up if there is no answer.
const SILENCE: Duration = Duration::from_secs(10);
const TEST_AGAIN: Duration = Duration::from_secs(5);
const NO_ANSWER: Duration = Duration::from_secs(20);

/// The server, as reached over HTTP.
pub struct Remote {
    url: String,
    token: String,
    device: u32,
    http: Client,
}

impl Remote {
    pub fn new(url: &str, token: &str) -> io::Result<Self> {
        let device = token.split_once(':').and_then(|(number, _)| number.parse().ok());
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(SILENCE)
            .tcp_keepalive_interval(TEST_AGAIN)
            .tcp_keepalive_retries(2)
            .tcp_user_timeout(NO_ANSWER)
            .build()
            .map_err(io::Error::other)?;
        Ok(Self {
            url: url.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            device: device.ok_or_else(|| io::Error::other("this is not a device token"))?,
            http,
        })
    }

    pub fn device(&self) -> u32 {
        self.device
    }

    fn post(&self, path: &str, body: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, String> {
        let request = self.http.post(format!("{}/{path}", self.url)).bearer_auth(&self.token);
        let request = request.header(PROTOCOL_HEADER, PROTOCOL).body(body).timeout(timeout);
        let response = request.send().map_err(|e| if e.is_connect() { "offline".into() } else { e.to_string() })?;
        let version = response.headers().get(PROTOCOL_HEADER).and_then(|v| v.to_str().ok()?.parse::<u32>().ok());
        match version {
            Some(PROTOCOL) => {}
            Some(newer) if newer > PROTOCOL => return Err("the server is newer; please update this client".into()),
            Some(_) => return Err("the server is older than this client; please update the server".into()),
            None => return Err("this address doesn't answer like a file server".into()),
        }
        match response.status() {
            StatusCode::OK => Ok(response.bytes().map_err(|e| e.to_string())?.into()),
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
