//! 真的访问一次网站，看它命中哪条规则、走哪个节点、通不通
use super::api::Api;
use crate::uci::Config;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Url {
    pub https: bool,
    pub host: String,
    port: u16,
    path: String,
}

pub fn parse(s: &str) -> Result<Url, String> {
    let s = s.trim();
    let (scheme, rest) = s.split_once("://").unwrap_or(("https", s));
    let https = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => return Err("只支持 http 和 https 网址".into()),
    };
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, path) = rest.split_at(cut);
    let (host, port) = match host.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| "端口不对".to_string())?),
        None => (host, if https { 443 } else { 80 }),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if !is_host(&host) {
        return Err("网址不对，请给出 example.com 这样的域名或网址；中文域名要先转成 xn-- 形式".into());
    }
    let path = path.split('#').next().unwrap_or("");
    let path = if path.starts_with('/') && path.bytes().all(|b| b.is_ascii_graphic()) { path } else { "/" };
    Ok(Url { https, host, port, path: path.into() })
}

pub fn is_host(h: &str) -> bool {
    h.len() <= 253
        && h.contains('.')
        && h.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

pub fn mixed_port(api: &Api, cfg: &Config) -> u16 {
    let run = api.get("/configs").ok().and_then(|v| v["mixed-port"].as_u64()).filter(|p| *p > 0);
    run.unwrap_or_else(|| cfg.named("config").and_then(|s| s.i("mixed_port")).unwrap_or(7890) as u64) as u16
}

/// 返回（HTTP 状态码，毫秒，错误）；0 表示没连上
pub fn fetch(url: &str, proxy: Option<u16>, secs: u32) -> (u16, u64, String) {
    let mut c = Command::new("curl");
    c.args(["-s", "-S", "-o", "/dev/null", "-w", "%{http_code} %{time_total}", "-m", &secs.to_string()]);
    match proxy {
        Some(p) => c.args(["--noproxy", "", "-x", &format!("http://127.0.0.1:{p}")]),
        None => c.args(["--noproxy", "*"]),
    };
    let Ok(o) = c.arg("--").arg(url).stdin(Stdio::null()).output() else { return (0, 0, "缺少 curl".into()) };
    let out = String::from_utf8_lossy(&o.stdout);
    let mut f = out.split_whitespace();
    let code = f.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let ms = f.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) * 1000.0;
    let err = if code == 0 { String::from_utf8_lossy(&o.stderr).trim().to_string() } else { String::new() };
    (code, ms as u64, err)
}

/// 和局域网设备一样查域名，再看防火墙是不是直接放行了，没进内核
fn bypassed(host: &str, cfg: &Config) -> Option<IpAddr> {
    let m = cfg.named("config")?;
    let v4 = m.b("bypass_china", false);
    let v6 = m.b("bypass_china_ipv6", v4);
    if !v4 && !v6 {
        return None;
    }
    (host, 443).to_socket_addrs().ok()?.map(|a| a.ip()).find(|ip| {
        let (on, set) = if ip.is_ipv4() { (v4, "clashoo_china") } else { (v6, "clashoo_china6") };
        on && Command::new("nft")
            .args(["get", "element", "inet", "clashoo", set, &format!("{{ {ip} }}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

pub fn check(url: &str, cfg: &Config) -> Result<Value, String> {
    let u = parse(url)?;
    let full = format!("{}://{}:{}{}", if u.https { "https" } else { "http" }, u.host, u.port, u.path);
    let mut out = Map::new();
    out.insert("host".into(), json!(u.host));
    if let Some(ip) = bypassed(&u.host, cfg) {
        let (code, ms, err) = fetch(&full, None, 10);
        out.insert("result".into(), json!("直连：防火墙按“绕过大陆 IP”放行，没进内核，分流规则不生效"));
        out.insert("ip".into(), json!(ip.to_string()));
        reach(&mut out, code, ms, err);
        return Ok(out.into());
    }
    let api = Api::new(cfg);
    let port = mixed_port(&api, cfg);
    api.get("/version")?;
    let route = route(&api, port, &u)?;
    out.append(&mut route.clone());
    if route.get("error").is_none() {
        let (code, ms, err) = fetch(&full, Some(port), 12);
        reach(&mut out, code, ms, err);
    }
    out.insert("note".into(), json!("由路由器发起；只对某台设备生效的规则没有算进来"));
    Ok(out.into())
}

fn reach(out: &mut Map<String, Value>, code: u16, ms: u64, err: String) {
    out.insert("reachable".into(), json!(code > 0));
    if code > 0 {
        out.insert("http_status".into(), json!(code));
        out.insert("ms".into(), json!(ms));
    } else {
        out.insert("error".into(), json!(err));
    }
}

fn route(api: &Api, port: u16, u: &Url) -> Result<Map<String, Value>, String> {
    let logs = api.watch();
    std::thread::sleep(Duration::from_millis(150));
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(2))
        .map_err(|_| "内核的混合端口没有打开".to_string())?;
    let me = s.local_addr().map_err(|e| e.to_string())?.port().to_string();
    write!(s, "CONNECT {0}:{1} HTTP/1.1\r\nHost: {0}:{1}\r\n\r\n", u.host, u.port).map_err(|e| e.to_string())?;
    let from = format!("127.0.0.1:{me} ");
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(80));
        let v = api.get("/connections")?;
        let hit = v["connections"].as_array().into_iter().flatten().find(|c| c["metadata"]["sourcePort"].as_str() == Some(&me));
        if let Some(c) = hit {
            let mut chain: Vec<&str> = c["chains"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            chain.reverse();
            return Ok(describe(&rule(c), &chain));
        }
        let bad = logs.lock().unwrap().iter().find(|l| l.contains(&from) && l.contains(" error: ")).cloned();
        if let Some(l) = bad {
            return Ok(failed(api, &l));
        }
    }
    Err("等了 8 秒，内核没有给出结果；可以看 read_logs".into())
}

fn rule(c: &Value) -> String {
    let (r, p) = (c["rule"].as_str().unwrap_or(""), c["rulePayload"].as_str().unwrap_or(""));
    if p.is_empty() { r.into() } else { format!("{r}({p})") }
}

fn describe(rule: &str, chain: &[&str]) -> Map<String, Value> {
    let node = *chain.last().unwrap_or(&"");
    let what = match node {
        "DIRECT" | "COMPATIBLE" => "直连",
        "REJECT" | "REJECT-DROP" => "被规则拦截",
        _ => "走代理",
    };
    let mut m = Map::new();
    m.insert("result".into(), json!(what));
    m.insert("rule".into(), json!(rule));
    m.insert("groups".into(), json!(&chain[..chain.len().saturating_sub(1)]));
    m.insert("node".into(), json!(node));
    if what == "被规则拦截" {
        m.insert("error".into(), json!("规则拒绝了这次访问"));
    }
    m
}

/// 连不上的连接不在列表里，从日志取：dial 组 (match 规则/内容) 来源 --> 目标 error: 原因
fn failed(api: &Api, line: &str) -> Map<String, Value> {
    let (head, err) = line.split_once(" error: ").unwrap_or((line, ""));
    let (group, rest) = head.split_once("dial ").map(|x| x.1).unwrap_or("").split_once(" (match ").unwrap_or(("", ""));
    let rule = rest.rsplit_once(") 127.0.0.1:").map(|x| x.0).unwrap_or("");
    let rule = &match rule.split_once('/') {
        Some((r, p)) if !p.is_empty() => format!("{r}({p})"),
        _ => rule.trim_end_matches('/').to_string(),
    };
    let all = api.get("/proxies").unwrap_or(Value::Null);
    let mut chain = vec![group.to_string()];
    while let Some(n) = all["proxies"][chain.last().unwrap()]["now"].as_str().filter(|n| !n.is_empty() && chain.len() < 10) {
        chain.push(n.into());
    }
    let chain: Vec<&str> = chain.iter().map(String::as_str).collect();
    let mut m = describe(rule, &chain);
    m.insert("reachable".into(), json!(false));
    m.insert("error".into(), json!(err));
    m
}

#[cfg(test)]
mod t {
    use super::*;
    #[test]
    fn url() {
        let u = parse("https://Claude.ai/chat?x=1#y").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.path.as_str(), u.https), ("claude.ai", 443, "/chat?x=1", true));
        assert_eq!(parse("http://a.b:8080").unwrap().port, 8080);
        for bad in ["", "abc", "-x.com", "ftp://a.b", "a b.com", "a.b:xx", "https://u:p@a.b", "中文.com", "$(id).com"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
