//! 提供给 AI 的工具
use super::{api::{enc, Api}, apply::{self, Plan}, mask::SUB_LIST, site};
use crate::uci::{Config, Opt, Section};
use serde_json::{json, Value};
use std::net::IpAddr;
use std::process::{Command, Stdio};

type Res = Result<Value, String>;

enum Kind {
    Bool,
    One(&'static [&'static str]),
    Num(i64, i64),
    Ports,
}
use Kind::*;

/// 名称、取值、说明、是否要重启才生效
const SETTINGS: [(&str, Kind, &str, bool); 22] = [
    ("p_mode", One(&["rule", "global", "direct"]), "代理模式：按规则 / 全部代理 / 全部直连", false),
    ("transparent_mode", One(&["redirect-tproxy", "tproxy", "tun-mixed", "tun-system", "tun-gvisor"]), "接管局域网流量的方式", true),
    ("enhanced_mode", One(&["fake-ip", "redir-host"]), "DNS 模式", false),
    ("bypass_china", Bool, "绕过大陆 IPv4：国内 IP 直接放行，不进内核", false),
    ("bypass_china_ipv6", Bool, "绕过大陆 IPv6", false),
    ("bypass_port_mode", One(&["all", "common", "custom"]), "代理哪些端口：全部 / 常用 / 自定义", false),
    ("bypass_port_custom", Ports, "自定义端口，如 80,443,8000-9000", false),
    ("ipv4_proxy", Bool, "代理 IPv4", false),
    ("ipv6_proxy", Bool, "代理 IPv6", false),
    ("enable_ipv6", Bool, "DNS 返回 IPv6 地址", false),
    ("ipv4_dns_hijack", Bool, "接管 IPv4 DNS", false),
    ("ipv6_dns_hijack", Bool, "接管 IPv6 DNS", false),
    ("dns_leak_protect", Bool, "防 DNS 泄露", false),
    ("dns_respect_rules", Bool, "DNS 查询按分流规则走", false),
    ("dns_loopback_compat", Bool, "兼容填了 127.0.0.1 的 DNS", false),
    ("sniffer_streaming", Bool, "域名嗅探，提高流媒体识别", false),
    ("block_quic", Bool, "拦截 QUIC，让视频网站改用 TCP", false),
    ("fake_ip_ping_hijack", Bool, "让 fake-ip 地址能 ping 通", false),
    ("allow_lan", Bool, "局域网设备可以直接用代理端口", false),
    ("level", One(&["silent", "error", "warning", "info", "debug"]), "内核日志级别", false),
    ("auto_subscription_update", Bool, "自动更新订阅", false),
    ("subscription_update_interval", Num(1, 720), "自动更新订阅的间隔（小时）", false),
];

fn tool(name: &str, title: &str, desc: &str, props: Value, need: &[&str], write: bool) -> Value {
    json!({
        "name": name, "title": title, "description": desc,
        "inputSchema": { "type": "object", "properties": props, "required": need, "additionalProperties": false },
        "annotations": { "readOnlyHint": !write, "destructiveHint": name == "service", "openWorldHint": false },
    })
}

pub fn list() -> Value {
    let s = |d: &str| json!({ "type": "string", "description": d });
    json!([
        tool("status", "运行状态", "Clashoo 是否在运行、用什么内核和模式、有哪些配置、自定义规则、可撤销的修改，以及最近一次修改的结果。", json!({}), &[], false),
        tool("check_site", "检查网站", "让路由器真的访问一次网站，返回命中的规则、经过的策略组和节点、通不通、失败原因。用户说某网站打不开、走错节点时先用它。",
            json!({ "url": s("网址或域名") }), &["url"], false),
        tool("read_logs", "看日志", "读日志。core：内核；service：启动、重载、报错；update：订阅和内核更新。",
            json!({ "source": { "type": "string", "enum": ["core", "service", "update"] }, "lines": { "type": "integer", "minimum": 1, "maximum": 300, "description": "默认 80" }, "filter": s("只要包含这段文字的行") }), &["source"], false),
        tool("get_settings", "看设置", "列出可以修改的设置、当前值、可选值和含义。", json!({}), &[], false),
        tool("change_settings", "改设置", "修改一项或多项设置并立即生效。会自动备份；改完网络变差会自动还原。名称和可选值见 get_settings。",
            json!({ "changes": { "type": "object", "description": "例如 {\"block_quic\": true, \"p_mode\": \"rule\"}", "minProperties": 1 } }), &["changes"], true),
        tool("set_site_route", "指定网站走向", "让一个域名（含子域名）或 IP 段固定走某个出口，优先于订阅规则，更新订阅也不会丢。",
            json!({ "site": s("域名、IP 或网段，如 claude.ai、1.2.3.0/24"), "target": s("direct 直连 / proxy 主代理 / reject 拦截 / home 家宽 / default 取消指定 / 或策略组的完整名称（见 list_nodes）") }), &["site", "target"], true),
        tool("list_nodes", "看节点", "不带参数：列出策略组和当前选中的节点。带 group：列出组里的节点和最近延迟。", json!({ "group": s("策略组名称") }), &[], false),
        tool("test_nodes", "测延迟", "测一个策略组里所有节点的延迟（毫秒），没列出来的就是连不上。", json!({ "group": s("策略组名称") }), &["group"], false),
        tool("select_node", "换节点", "在手动选择的策略组里切换节点，立即生效。", json!({ "group": s("策略组名称"), "node": s("节点或下级策略组名称") }), &["group", "node"], true),
        tool("update_subscription", "更新订阅", "在后台更新全部订阅，用 read_logs(update) 看结果。", json!({}), &[], true),
        tool("switch_config", "切换配置", "换用另一个已有的配置文件，名称见 status。", json!({ "name": s("配置文件名") }), &["name"], true),
        tool("service", "启停服务", "启动、停止或重启 Clashoo。停止后全家都不走代理，先问用户。", json!({ "action": { "type": "string", "enum": ["start", "stop", "restart"] } }), &["action"], true),
        tool("undo", "撤销修改", "撤销最近一次通过 AI 做的设置修改，可连续撤销，最多 10 次。换节点、启停服务不在内。", json!({}), &[], true),
    ])
}

pub fn call(name: &str, a: &Value, cfg: &Config) -> Option<Res> {
    let arg = |k: &str| a[k].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or(format!("缺少参数 {k}"));
    Some(match name {
        "status" => status(cfg),
        "check_site" => arg("url").and_then(|u| site::check(u, cfg)),
        "read_logs" => arg("source").and_then(|s| logs(s, a)),
        "get_settings" => Ok(settings(cfg)),
        "change_settings" => change(&a["changes"], cfg),
        "set_site_route" => arg("site").and_then(|s| set_route(s, arg("target")?, cfg)),
        "list_nodes" => nodes(a["group"].as_str().unwrap_or("").trim(), cfg),
        "test_nodes" => arg("group").and_then(|g| delay(g, cfg)),
        "select_node" => arg("group").and_then(|g| select(g, arg("node")?, cfg)),
        "update_subscription" => rpc("subscription_update_all"),
        "switch_config" => arg("name").and_then(|n| switch(n, cfg)),
        "service" => arg("action").and_then(|s| match s {
            "start" | "stop" | "restart" => rpc(s),
            _ => Err("action 只能是 start、stop、restart".into()),
        }),
        "undo" => apply::undo(cfg),
        _ => return None,
    })
}

fn rpc(method: &str) -> Res {
    let o = Command::new("ubus").args(["-t", "30", "call", "luci.clashoo", method]).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    serde_json::from_slice(&o.stdout).map_err(|_| "管理后台没有回应".into())
}

fn status(cfg: &Config) -> Res {
    let st = rpc("status")?;
    let mut r = json!({});
    for k in ["running", "config", "proxy_mode", "core_type", "effective_tcp_mode", "effective_udp_mode", "enhanced_mode",
        "health_status", "health_detail", "start_error", "runtime_degraded", "runtime_degrade_reason"] {
        if !st[k].is_null() && st[k] != "" {
            r[k] = st[k].clone();
        }
    }
    if cfg.named("config").is_some_and(|s| s.trimmed("dcore") == "6") {
        r["core_type"] = json!("concord");
    }
    if let Ok(v) = Api::new(cfg).get("/version") {
        r["core_version"] = v["version"].clone();
    }
    r["configs"] = configs().into_iter().map(|c| c.0).collect();
    let subs = std::fs::read_to_string(SUB_LIST).unwrap_or_default();
    r["subscriptions"] = subs.lines().filter_map(|l| l.split_once('#')).map(|x| x.0.trim()).collect();
    r["site_routes"] = cfg.each("addtype").map(|s| json!({ "site": s.trimmed("ipaaddr"), "type": s.trimmed("type"), "target": s.trimmed("pgroup") })).collect();
    if let Some(h) = cfg.named("landing").filter(|s| s.b("enabled", false)) {
        r["home_exit"] = json!({ "sites": h.list("match").unwrap_or_default(), "groups": h.list("group").unwrap_or_default() });
    }
    r["undoable"] = apply::undo_list().iter().rev().map(|u| u["what"].clone()).collect();
    let j = apply::job();
    if !j.is_null() {
        r["last_change"] = apply::report(&j);
    }
    Ok(r)
}

fn logs(source: &str, a: &Value) -> Res {
    let m = match source {
        "core" => "read_core_log",
        "service" => "read_log",
        "update" => "read_update_merged_log",
        _ => return Err("source 只能是 core、service、update".into()),
    };
    let v = rpc(m)?;
    let n = a["lines"].as_u64().unwrap_or(80).clamp(1, 300) as usize;
    let f = a["filter"].as_str().unwrap_or("");
    let l: Vec<&str> = v["content"].as_str().unwrap_or("").lines().filter(|l| !l.trim().is_empty() && l.contains(f)).collect();
    Ok(json!({ "lines": &l[l.len().saturating_sub(n)..] }))
}

fn transparent(m: &Section) -> String {
    match (m.trimmed("tcp_mode"), m.trimmed("udp_mode")) {
        ("tun", "tun") => format!("tun-{}", m.s("stack", "system")),
        ("redirect", "tproxy") => "redirect-tproxy".into(),
        ("tproxy", "tproxy") => "tproxy".into(),
        (t, u) => format!("自定义（tcp {t}，udp {u}）"),
    }
}

fn settings(cfg: &Config) -> Value {
    let Some(m) = cfg.named("config") else { return json!([]) };
    SETTINGS
        .iter()
        .map(|(k, kind, desc, _)| {
            let raw = m.trimmed(k);
            let (now, allow) = match kind {
                _ if *k == "transparent_mode" => (json!(transparent(m)), json!(one(kind))),
                Bool if raw.is_empty() => (Value::Null, json!("true / false")),
                Bool => (json!(m.b(k, false)), json!("true / false")),
                One(l) => (json!(raw), json!(l)),
                Num(a, b) => (json!(raw), json!(format!("{a}-{b}"))),
                Ports => (json!(raw), json!("端口列表")),
            };
            json!({ "name": k, "value": now, "allowed": allow, "meaning": desc })
        })
        .collect()
}

fn one(k: &Kind) -> &'static [&'static str] {
    if let One(l) = k { l } else { &[] }
}

fn change(c: &Value, cfg: &Config) -> Res {
    let c = c.as_object().filter(|c| !c.is_empty()).ok_or("changes 要写成 {\"名称\": 值}")?;
    let mut p = Plan::default();
    for (k, v) in c {
        let (_, kind, desc, restart) = SETTINGS.iter().find(|s| s.0 == k).ok_or(format!("没有 {k} 这个设置，见 get_settings"))?;
        let v = match v {
            Value::String(s) => s.trim().to_string(),
            Value::Bool(_) | Value::Number(_) => v.to_string(),
            _ => return Err(format!("{k} 的值不对")),
        };
        let val = match kind {
            Bool => match v.as_str() {
                "true" | "1" => "1".to_string(),
                "false" | "0" => "0".to_string(),
                _ => return Err(format!("{k} 只能是 true 或 false")),
            },
            One(l) => l.contains(&v.as_str()).then(|| v.clone()).ok_or(format!("{k} 只能是 {}", l.join("、")))?,
            Num(a, b) => v.parse::<i64>().ok().filter(|n| (*a..=*b).contains(n)).ok_or(format!("{k} 要在 {a} 到 {b} 之间"))?.to_string(),
            Ports => ports(&v).ok_or(format!("{k} 要写成 80,443,8000-9000"))?,
        };
        let n = p.what.len();
        p.what.push(format!("{desc}（{k}）改为 {val}"));
        let before = p.len();
        if k == "transparent_mode" {
            let (t, u, s) = match val.as_str() {
                "redirect-tproxy" => ("redirect", "tproxy", None),
                "tproxy" => ("tproxy", "tproxy", None),
                tun => ("tun", "tun", tun.strip_prefix("tun-")),
            };
            let tun = s.is_some();
            let mut set = |k: &str, v: &str| p.set(cfg, "config", k, Some(Opt::One(v.into())));
            set("tcp_mode", t);
            set("udp_mode", u);
            set("tun_mode", if tun { "1" } else { "0" });
            if let Some(s) = s {
                set("stack", s);
                set("enable_udp", "1");
            }
        } else {
            let same = matches!(kind, Bool) && cfg.named("config").is_some_and(|m| m.opt(k).is_some() && m.b(k, false) == (val == "1") && m.b(k, true) == (val == "1"));
            if !same {
                p.set(cfg, "config", k, Some(Opt::One(val.clone())));
            }
        }
        if p.len() == before {
            p.what.truncate(n);
            continue;
        }
        p.restart |= restart;
        p.may_lose_world |= k == "p_mode" && val == "direct";
    }
    p.run(cfg)
}

fn ports(v: &str) -> Option<String> {
    let l: Vec<&str> = v.split([',', ' ']).filter(|s| !s.is_empty()).collect();
    let ok = |s: &str| s.parse::<u16>().is_ok_and(|p| p > 0);
    let good = !l.is_empty() && l.iter().all(|s| match s.split_once('-') {
        Some((a, b)) => ok(a) && ok(b) && a.parse::<u16>().ok() <= b.parse::<u16>().ok(),
        None => ok(s),
    });
    good.then(|| l.join(","))
}

/// 返回（规则类型，内容）
fn matcher(s: &str) -> Result<(&'static str, String), String> {
    let (ip, len) = s.split_once('/').map_or((s, None), |(a, b)| (a, Some(b)));
    if let Ok(a) = ip.parse::<IpAddr>() {
        let max = if a.is_ipv4() { 32 } else { 128 };
        let n = len.map_or(Ok(max), str::parse::<u8>).ok().filter(|n| *n <= max).ok_or("网段不对")?;
        return Ok(("IP-CIDR", format!("{a}/{n}")));
    }
    Ok(("DOMAIN-SUFFIX", site::parse(s)?.host))
}

fn set_route(s: &str, target: &str, cfg: &Config) -> Res {
    let (kind, addr) = matcher(s)?;
    let home = cfg.named("landing");
    let to = match target.to_ascii_lowercase().as_str() {
        "direct" => Some("DIRECT"),
        "proxy" => Some("__PROXY__"),
        "reject" => Some("REJECT"),
        "home" | "default" => None,
        _ => {
            let all = Api::new(cfg).get("/proxies")?;
            if target.contains(',') || !all["proxies"][target]["all"].is_array() {
                return Err(format!("没有“{target}”这个策略组，见 list_nodes"));
            }
            Some(target)
        }
    };
    let to_home = target.eq_ignore_ascii_case("home");
    if to_home && !home.is_some_and(|h| h.b("enabled", false) && !h.trimmed("server").is_empty()) {
        return Err("还没设置家宽，要先在「配置 → 代理 → 家宽落地」里填好家宽节点".into());
    }
    let mut p = Plan::default();
    p.what.push(format!("{addr} 改走 {target}"));

    // 家宽名单优先于自定义规则，改走别处时要先从名单里去掉
    if let Some(h) = home {
        let old = h.list("match").unwrap_or_default();
        let mut l: Vec<String> = old.iter().filter(|x| x.trim() != addr).cloned().collect();
        if to_home {
            l.insert(0, addr.clone());
        }
        if l != old && !(to_home && old.iter().any(|x| x.trim() == addr)) {
            p.set(cfg, "landing", "match", (!l.is_empty()).then_some(Opt::List(l)));
        }
    }
    let at = cfg.all().iter().position(|x| x.kind == "addtype").unwrap_or(cfg.all().len());
    let hits: Vec<usize> = (0..cfg.all().len()).filter(|i| cfg.all()[*i].kind == "addtype" && matcher(cfg.all()[*i].trimmed("ipaaddr")).is_ok_and(|m| m.1 == addr)).collect();
    if let (Some(t), [i]) = (to, &hits[..]) {
        let x = &cfg.all()[*i];
        if *i == at && x.trimmed("pgroup") == t && x.trimmed("type") == kind {
            return Plan::default().run(cfg);
        }
    }
    let base: String = addr.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let free = |tag: &str| (0..).map(|n| format!("ai_{base}{tag}{}", if n == 0 { String::new() } else { format!("_{n}") })).find(|n| cfg.named(n).is_none()).unwrap();
    // 从后往前删，前面的序号才不会变
    for (n, i) in hits.iter().enumerate().rev() {
        p.del(cfg, *i, &free(&format!("_old{n}")));
    }
    if let Some(t) = to {
        let mut opts = vec![("type".to_string(), Opt::One(kind.into())), ("ipaaddr".into(), Opt::One(addr)), ("pgroup".into(), Opt::One(t.into()))];
        if kind != "DOMAIN-SUFFIX" {
            opts.push(("res".into(), Opt::One("1".into())));
        }
        let s = Section { kind: "addtype".into(), name: String::new(), opts };
        p.new_section(&free(""), &s, at.min(cfg.all().len() - hits.len()));
    }
    p.run(cfg)
}

fn group<'a>(all: &'a Value, g: &str) -> Result<&'a Value, String> {
    Some(&all["proxies"][g]).filter(|v| v["all"].is_array()).ok_or(format!("没有“{g}”这个策略组，先用 list_nodes 看名称"))
}

fn nodes(g: &str, cfg: &Config) -> Res {
    let all = Api::new(cfg).get("/proxies")?;
    let names = |v: &Value| -> Vec<String> { v["all"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect() };
    if !g.is_empty() {
        let v = group(&all, g)?;
        let l: Vec<Value> = names(v)
            .iter()
            .map(|n| json!({ "name": n, "ms": all["proxies"][n]["history"].as_array().and_then(|h| h.last()).map(|h| h["delay"].clone()) }))
            .collect();
        return Ok(json!({ "group": g, "type": v["type"], "now": v["now"], "nodes": l }));
    }
    let map = all["proxies"].as_object().ok_or("内核没有返回节点")?;
    let mut order = names(&all["proxies"]["GLOBAL"]);
    order.extend(map.keys().cloned());
    let mut seen = std::collections::HashSet::new();
    let l: Vec<Value> = order
        .iter()
        .filter(|n| *n != "GLOBAL" && map.get(*n).is_some_and(|v| v["all"].is_array()) && seen.insert(n.as_str()))
        .map(|n| json!({ "name": n, "now": map[n]["now"], "manual": map[n]["type"] == "Selector", "count": names(&map[n]).len() }))
        .collect();
    Ok(json!({ "groups": l }))
}

fn delay(g: &str, cfg: &Config) -> Res {
    let api = Api::new(cfg);
    group(&api.get("/proxies")?, g)?;
    let v = api.send("GET", &format!("/group/{}/delay?url={}&timeout=3000", enc(g), enc("https://www.gstatic.com/generate_204")), None, 40)?;
    let mut l: Vec<(&String, u64)> = v.as_object().into_iter().flatten().filter_map(|(k, d)| Some((k, d.as_u64()?))).collect();
    l.sort_by_key(|x| x.1);
    Ok(json!({ "group": g, "nodes": l.iter().map(|(n, d)| json!({ "name": n, "ms": d })).collect::<Vec<_>>() }))
}

fn select(g: &str, n: &str, cfg: &Config) -> Res {
    let api = Api::new(cfg);
    let all = api.get("/proxies")?;
    let v = group(&all, g)?;
    if v["type"] != "Selector" {
        return Err(format!("“{g}”是自动选择的组，不能手动换"));
    }
    if !v["all"].as_array().is_some_and(|a| a.iter().any(|x| x == n)) {
        return Err(format!("“{g}”里没有“{n}”"));
    }
    api.select(g, n)?;
    Ok(json!({ "group": g, "was": v["now"], "now": n }))
}

/// 返回（文件名，路径，类型）
fn configs() -> Vec<(String, String, &'static str)> {
    let mut l = Vec::new();
    for (d, t) in [("sub", "1"), ("upload", "2"), ("custom", "3")] {
        let dir = format!("/usr/share/clashoo/config/{d}");
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".yaml") || n.ends_with(".yml") {
                l.push((n.clone(), format!("{dir}/{n}"), t));
            }
        }
    }
    l.sort();
    l
}

fn switch(name: &str, cfg: &Config) -> Res {
    if cfg.named("config").is_some_and(|m| m.trimmed("core_type") == "singbox") {
        return Err("sing-box 内核暂不支持在这里切换配置".into());
    }
    let (n, path, t) = configs().into_iter().find(|c| c.0 == name).ok_or(format!("没有“{name}”这个配置，见 status"))?;
    let mut p = Plan::default();
    p.what.push(format!("配置切换为 {n}"));
    p.set(cfg, "config", "use_config", Some(Opt::One(path)));
    p.set(cfg, "config", "config_type", Some(Opt::One(t.into())));
    p.run(cfg)
}

#[cfg(test)]
mod t {
    use super::*;
    #[test]
    fn args() {
        assert_eq!(ports("80, 443,8000-9000").as_deref(), Some("80,443,8000-9000"));
        assert!(ports("0").is_none() && ports("9-1").is_none() && ports("80;id").is_none() && ports("").is_none());
        assert_eq!(matcher("https://Claude.ai/x").unwrap(), ("DOMAIN-SUFFIX", "claude.ai".into()));
        assert_eq!(matcher("1.2.3.4").unwrap(), ("IP-CIDR", "1.2.3.4/32".into()));
        assert_eq!(matcher("fd00::/8").unwrap(), ("IP-CIDR", "fd00::/8".into()));
        assert!(matcher("1.2.3.0/99").is_err() && matcher("a,DIRECT").is_err());
        assert_eq!(list().as_array().unwrap().len(), 13);
    }
}
