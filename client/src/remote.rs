use fileserver_core::protocol::{Envelope, Part, ReadRequest, Reply};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use std::io;
use std::time::Duration;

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
            .timeout(Duration::from_secs(60))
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

    fn post(&self, path: &str, body: Vec<u8>) -> Result<Vec<u8>, String> {
        let request = self.http.post(format!("{}/{path}", self.url)).bearer_auth(&self.token).body(body);
        let response = request.send().map_err(|e| if e.is_connect() { "offline".into() } else { e.to_string() })?;
        match response.status() {
            StatusCode::OK => Ok(response.bytes().map_err(|e| e.to_string())?.into()),
            StatusCode::UNAUTHORIZED => Err("the server doesn't accept this device".into()),
            status => Err(format!("the server answered {status}")),
        }
    }

    pub fn exchange(&self, envelope: &Envelope) -> Result<Reply, String> {
        let body = postcard::to_stdvec(envelope).map_err(|e| e.to_string())?;
        postcard::from_bytes(&self.post("exchange", body)?).map_err(|e| e.to_string())
    }

    /// The part still has to be checked.
    pub fn read(&self, request: ReadRequest) -> Result<Part, String> {
        let body = postcard::to_stdvec(&request).map_err(|e| e.to_string())?;
        postcard::from_bytes(&self.post("read", body)?).map_err(|e| e.to_string())
    }
}
