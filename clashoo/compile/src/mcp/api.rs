//! 读写内核的控制接口
use crate::uci::Config;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Api {
    port: u16,
    secret: String,
}

impl Api {
    /// 以正在运行的配置为准，界面上改了还没生效的不算
    pub fn new(cfg: &Config) -> Api {
        let run: Value = std::fs::read("/etc/clashoo/config.yaml")
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        let opt = |k| cfg.named("config").map(|s| s.trimmed(k).to_string()).unwrap_or_default();
        let port = match run["external-controller"].as_str() {
            Some(s) => s.rsplit(':').next().unwrap_or("").to_string(),
            None => opt("dash_port"),
        };
        Api {
            port: port.parse().unwrap_or(9090),
            secret: run["secret"].as_str().map(str::to_string).unwrap_or_else(|| opt("dash_pass")),
        }
    }

    fn open(&self, method: &str, path: &str, body: &str, secs: u64) -> std::io::Result<BufReader<TcpStream>> {
        let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.port)), Duration::from_secs(2))?;
        s.set_read_timeout(Some(Duration::from_secs(secs)))?;
        s.set_write_timeout(Some(Duration::from_secs(5)))?;
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.secret,
            body.len()
        )?;
        Ok(BufReader::new(s))
    }

    pub fn send(&self, method: &str, path: &str, body: Option<Value>, secs: u64) -> Result<Value, String> {
        let off = |_| "内核没有回应，可能没在运行".to_string();
        let mut r = self.open(method, path, &body.map(|b| b.to_string()).unwrap_or_default(), secs).map_err(off)?;
        let (code, chunked, len) = head(&mut r).map_err(off)?;
        let mut data = Vec::new();
        if chunked {
            loop {
                let mut l = String::new();
                r.read_line(&mut l).map_err(off)?;
                let n = u64::from_str_radix(l.trim().split(';').next().unwrap_or(""), 16).unwrap_or(0);
                if n == 0 {
                    break;
                }
                r.by_ref().take(n).read_to_end(&mut data).map_err(off)?;
                r.read_line(&mut l).map_err(off)?;
            }
        } else if code != 204 {
            r.take(len.unwrap_or(u64::MAX)).read_to_end(&mut data).map_err(off)?;
        }
        let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
        if (200..300).contains(&code) {
            return Ok(v);
        }
        Err(format!("内核拒绝了请求（HTTP {code}）{}", v["message"].as_str().unwrap_or("")))
    }

    pub fn get(&self, path: &str) -> Result<Value, String> {
        self.send("GET", path, None, 6)
    }

    pub fn select(&self, group: &str, name: &str) -> Result<(), String> {
        self.send("PUT", &format!("/proxies/{}", enc(group)), Some(json!({ "name": name })), 6).map(|_| ())
    }

    /// 后台收日志；内核默认只写警告，这里能拿到每条连接的匹配结果
    pub fn watch(&self) -> Arc<Mutex<Vec<String>>> {
        let out = Arc::new(Mutex::new(Vec::new()));
        if let Ok(r) = self.open("GET", "/logs?level=info", "", 30) {
            let o = out.clone();
            std::thread::spawn(move || {
                for l in r.lines().map_while(Result::ok).filter(|l| l.starts_with('{')) {
                    if let Some(p) = serde_json::from_str::<Value>(&l).ok().and_then(|v| v["payload"].as_str().map(str::to_string)) {
                        o.lock().unwrap().push(p);
                    }
                }
            });
        }
        out
    }
}

fn head(r: &mut impl BufRead) -> std::io::Result<(u16, bool, Option<u64>)> {
    let mut l = String::new();
    r.read_line(&mut l)?;
    let code = l.split(' ').nth(1).and_then(|c| c.parse().ok()).ok_or(std::io::ErrorKind::InvalidData)?;
    let (mut chunked, mut len) = (false, None);
    loop {
        l.clear();
        if r.read_line(&mut l)? == 0 || l.trim().is_empty() {
            return Ok((code, chunked, len));
        }
        let h = l.to_ascii_lowercase();
        if let Some(v) = h.strip_prefix("content-length:") {
            len = v.trim().parse().ok();
        } else if h.starts_with("transfer-encoding:") {
            chunked = h.contains("chunked");
        }
    }
}

pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}
