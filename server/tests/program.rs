//! Starts the program itself, as an administrator would.

use holdall_core::protocol::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn status(address: &str, token: &str) -> String {
    let requests = vec![Request::Feed { since: 0 }];
    let envelope = Envelope { installation: [1; 16], server: None, reached: None, next_change: u64::MAX, requests };
    let body = postcard::to_stdvec(&envelope).unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    let head = format!(
        "POST /exchange HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n{PROTOCOL_HEADER}: {PROTOCOL}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).unwrap();
    String::from_utf8(answer[9..12].to_vec()).unwrap()
}

#[test]
fn a_printed_token_opens_the_running_server() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("program");
    let _ = std::fs::remove_dir_all(&folder);
    let program = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_holdall-server"));
        command.arg("--data").arg(&folder).args(arguments);
        command
    };

    let added = program(&["add-device", "laptop"]).output().unwrap();
    assert!(added.status.success(), "{added:?}");
    let token = String::from_utf8(added.stdout).unwrap();

    let mut server = Running(program(&["serve", "--listen", "127.0.0.1:0"]).stderr(Stdio::piped()).spawn().unwrap());
    let mut line = String::new();
    BufReader::new(server.0.stderr.take().unwrap()).read_line(&mut line).unwrap();
    let address = line.trim().strip_prefix("listening on ").expect(&line);

    assert_eq!(status(address, token.trim()), "200");
    assert_eq!(status(address, "1:wrong"), "401");
}
