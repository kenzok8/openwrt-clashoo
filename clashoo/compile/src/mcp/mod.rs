//! 给 AI 用的接口（MCP，Streamable HTTP）。由 uhttpd 按 CGI 启动，答完就退出，平时不占内存。
mod api;
mod apply;
mod mask;
mod site;
mod tools;

use crate::uci::Config;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::{env, fs};

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_BODY: usize = 256 * 1024;

const GUIDE: &str = "这是用户路由器上的 Clashoo（mihomo / Concord 代理）。用户已允许你直接检查和修改，不用让用户自己操作。\n\
排查打不开网站：先 check_site，再按结果处理；不清楚整体情况时看 status 和 read_logs。\n\
修改前会自动备份，改完网络变差会自动还原；undo 可以撤销上一次修改。\n\
改完用 check_site 确认效果，再用简单的话告诉用户改了什么。停止服务会让全家断开代理，先问用户。";

pub fn serve() -> ! {
    let mut kind = "application/json";
    let (status, body) = match request() {
        Ok(Some(Value::String(s))) => {
            kind = "text/plain; charset=utf-8";
            ("200 OK", s)
        }
        Ok(Some(v)) => ("200 OK", v.to_string()),
        Ok(None) => ("202 Accepted", String::new()),
        Err((status, msg)) => (status, json!({ "error": msg }).to_string()),
    };
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "Status: {status}\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\r\n{body}");
    let _ = out.flush();
    std::process::exit(0)
}

pub fn work() -> ! {
    apply::work()
}

fn var(k: &str) -> String {
    env::var(k).unwrap_or_default()
}

fn request() -> Result<Option<Value>, (&'static str, &'static str)> {
    let cfg = Config::load("clashoo").map_err(|_| ("500 Internal Server Error", "cannot read settings"))?;
    let token = cfg.named("mcp").filter(|s| s.b("enabled", false)).map(|s| s.trimmed("token")).unwrap_or("");
    if token.len() < 16 {
        return Err(("404 Not Found", "disabled"));
    }
    if !from_lan(&var("REMOTE_ADDR")) {
        return Err(("403 Forbidden", "LAN only"));
    }
    // 浏览器里的其他网页不许调用
    let origin = var("HTTP_ORIGIN");
    if !origin.is_empty() && origin.split("://").nth(1) != Some(var("HTTP_HOST").as_str()) {
        return Err(("403 Forbidden", "bad origin"));
    }
    // 密钥放在链接里，用户只要复制一个链接；也认标准的 Authorization 头
    let (auth, path) = (var("HTTP_AUTHORIZATION"), var("PATH_INFO"));
    if !same(path.trim_matches('/'), token) && !auth.strip_prefix("Bearer ").is_some_and(|t| same(t.trim(), token)) {
        return Err(("401 Unauthorized", "bad token"));
    }
    // MCP 客户端用 GET 是想开事件流，要回 405；其他 GET 是 AI 或用户直接打开链接，给说明
    if var("REQUEST_METHOD") == "GET" && !var("HTTP_ACCEPT").contains("text/event-stream") {
        return Ok(Some(Value::String(manual(token))));
    }
    if var("REQUEST_METHOD") != "POST" {
        return Err(("405 Method Not Allowed", "POST only"));
    }
    let len: usize = var("CONTENT_LENGTH").parse().unwrap_or(0);
    if len == 0 || len > MAX_BODY {
        return Err(("400 Bad Request", "bad length"));
    }
    let mut body = Vec::new();
    std::io::stdin().take(len as u64).read_to_end(&mut body).map_err(|_| ("400 Bad Request", "read failed"))?;
    let msg: Value = serde_json::from_slice(&body).map_err(|_| ("400 Bad Request", "bad json"))?;
    Ok(match msg {
        Value::Array(a) => {
            let r: Vec<Value> = a.iter().filter_map(|m| answer(m, &cfg)).collect();
            (!r.is_empty()).then_some(Value::Array(r))
        }
        m => answer(&m, &cfg),
    })
}

/// 直接打开链接时看到的说明，AI 照着做就能用，不用先配置
fn manual(token: &str) -> String {
    let scheme = if matches!(var("HTTPS").as_str(), "" | "off") { "http" } else { "https" };
    let url = format!("{scheme}://{}/cgi-bin/clashoo-mcp/{token}", var("HTTP_HOST"));
    let k = if scheme == "https" { "-k " } else { "" };
    let mut t = format!("{GUIDE}\n\n\
【马上用】在用户电脑上用命令调用，不用安装或配置。把 name 和 arguments 换成下面的工具和参数，结果在 result.content[0].text：\n\
curl -s --noproxy '*' {k}'{url}' -H 'Content-Type: application/json' -d '{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{{\"name\":\"status\",\"arguments\":{{}}}}}}'\n\n\
【以后也能用】问用户要不要长期接入。要的话，把这个链接加成 MCP 服务器（Streamable HTTP），不用填别的。Claude Code 的命令：\n\
claude mcp add --scope user --transport http clashoo '{url}'\n\n\
链接相当于密码，不要发到别处。\n\n【工具】\n");
    for x in tools::list().as_array().into_iter().flatten() {
        let s = &x["inputSchema"];
        t += &format!("- {}：{}\n", x["name"].as_str().unwrap_or(""), x["description"].as_str().unwrap_or(""));
        if s["properties"].as_object().is_some_and(|p| !p.is_empty()) {
            t += &format!("  参数 {}，必填 {}\n", s["properties"], s["required"]);
        }
    }
    t
}

/// 通知没有 id，不用回答
fn answer(m: &Value, cfg: &Config) -> Option<Value> {
    let id = m.get("id").filter(|v| !v.is_null())?;
    let p = &m["params"];
    let r = match m["method"].as_str().unwrap_or("") {
        "initialize" => {
            let want = p["protocolVersion"].as_str().unwrap_or("");
            Ok(json!({
                "protocolVersion": VERSIONS.iter().find(|v| **v == want).unwrap_or(&VERSIONS[0]),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "clashoo", "version": env!("CARGO_PKG_VERSION") },
                "instructions": GUIDE,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools::list() })),
        "tools/call" => match tools::call(p["name"].as_str().unwrap_or(""), &p["arguments"], cfg) {
            Some(r) => {
                let (bad, text) = match r {
                    Ok(v) => (false, v.to_string()),
                    Err(e) => (true, e),
                };
                let text = mask::Mask::new(cfg).apply(&text);
                Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": bad }))
            }
            None => Err((-32602, "unknown tool")),
        },
        _ => Err((-32601, "method not found")),
    };
    Some(match r {
        Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }),
        Err((code, msg)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } }),
    })
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// 即使用户把管理页面开到公网，这个接口也只认内网；IPv6 内网设备常用公网地址，要和路由器同网段
fn from_lan(addr: &str) -> bool {
    let Ok(ip) = addr.parse::<IpAddr>() else { return false };
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local(),
        IpAddr::V6(a) => {
            let s = a.segments();
            a.is_loopback() || s[0] & 0xfe00 == 0xfc00 || s[0] & 0xffc0 == 0xfe80 || {
                // 只认 LAN 口（br-lan）上的前缀
                fs::read_to_string("/proc/net/if_inet6").unwrap_or_default().lines().any(|l| {
                    let f: Vec<&str> = l.split_whitespace().collect();
                    f.len() == 6
                        && f[5] == "br-lan"
                        && u128::from_str_radix(f[0], 16).is_ok_and(|x| x >> 64 == u128::from(a) >> 64)
                })
            }
        }
    }
}

#[cfg(test)]
mod t {
    #[test]
    fn lan() {
        for (a, w) in [("192.168.1.2", true), ("::ffff:10.0.0.2", true), ("::ffff:8.8.8.8", false), ("8.8.8.8", false),
            ("fd00::2", true), ("fe80::1", true), ("2001:db8::1", false), ("", false), ("100.64.0.1", false)] {
            assert_eq!(super::from_lan(a), w, "{a}");
        }
        assert!(super::same("abc", "abc") && !super::same("abc", "abd") && !super::same("abc", "ab"));
    }
}
