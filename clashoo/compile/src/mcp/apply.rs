//! 修改设置：记下反向操作，生效后检查网络，变差就自动还原
use super::{api::Api, site};
use crate::uci::{Config, Opt, Section};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DIR: &str = "/tmp/clashoo";
const LOCK: &str = "/tmp/clashoo/mcp.lock";
const JOB: &str = "/tmp/clashoo/mcp-job.json";
const UNDO: &str = "/etc/clashoo/mcp-undo.json";
const KEEP: usize = 10;

type Cmds = Vec<Vec<String>>;

/// 一组改动和它的反向操作，都是 uci 命令的参数
#[derive(Default)]
pub struct Plan {
    pub what: Vec<String>,
    go: Cmds,
    back: Cmds,
    pub restart: bool,
    /// 有意断开外网（比如改成全部直连）时，打不开外网不算变差
    pub may_lose_world: bool,
}

fn cmd(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn put(path: &str, v: Option<&Opt>) -> Cmds {
    match v {
        None => vec![cmd(&["delete", path])],
        Some(Opt::One(s)) => vec![cmd(&["set", &format!("{path}={s}")])],
        Some(Opt::List(l)) => {
            let mut c = vec![cmd(&["delete", path])];
            c.extend(l.iter().map(|x| cmd(&["add_list", &format!("{path}={x}")])));
            c
        }
    }
}

fn create(name: &str, s: &Section, at: usize) -> Cmds {
    let mut c = vec![cmd(&["set", &format!("clashoo.{name}={}", s.kind)])];
    for (k, v) in &s.opts {
        c.extend(put(&format!("clashoo.{name}.{k}"), Some(v)));
    }
    c.push(cmd(&["reorder", &format!("clashoo.{name}={at}")]));
    c
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.go.is_empty()
    }
    pub fn len(&self) -> usize {
        self.go.len()
    }
    fn add(&mut self, go: Cmds, back: Cmds) {
        self.go.extend(go);
        // 反向操作要倒着做
        self.back.splice(0..0, back);
    }
    pub fn set(&mut self, cfg: &Config, sec: &str, key: &str, v: Option<Opt>) {
        let old = cfg.named(sec).and_then(|s| s.opt(key));
        if old == v.as_ref() {
            return;
        }
        let path = format!("clashoo.{sec}.{key}");
        self.add(put(&path, v.as_ref()), put(&path, old));
    }
    /// 删掉第 i 个小节（全部小节里的序号），还原时用固定名字重建
    pub fn del(&mut self, cfg: &Config, i: usize, name: &str) {
        let s = &cfg.all()[i];
        let nth = cfg.all()[..i].iter().filter(|x| x.kind == s.kind).count();
        self.add(vec![cmd(&["delete", &format!("clashoo.@{}[{nth}]", s.kind)])], create(name, s, i));
    }
    pub fn new_section(&mut self, name: &str, s: &Section, at: usize) {
        self.add(create(name, s, at), vec![cmd(&["delete", &format!("clashoo.{name}")])]);
    }

    pub fn run(self, cfg: &Config) -> Result<Value, String> {
        if self.is_empty() {
            return Ok(json!({ "changed": false, "message": "已经是这样，不用改" }));
        }
        let back = json!({ "what": self.what, "go": self.go, "back": self.back, "restart": self.restart, "may_lose_world": self.may_lose_world });
        start(back, false, cfg)
    }
}

pub fn undo(cfg: &Config) -> Result<Value, String> {
    let mut j = undo_list().pop().ok_or("没有可以撤销的修改")?;
    let (go, back) = (j["back"].take(), j["go"].take());
    j["go"] = go;
    j["back"] = back;
    j["may_lose_world"] = json!(true);
    start(j, true, cfg)
}

pub fn undo_list() -> Vec<Value> {
    fs::read(UNDO).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn job() -> Value {
    fs::read(JOB).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

fn save(path: &str, v: &Value) -> Result<(), String> {
    let tmp = format!("{path}.tmp");
    fs::write(&tmp, v.to_string()).and_then(|_| fs::rename(&tmp, path)).map_err(|e| format!("写不进 {path}：{e}"))
}

fn lock() -> Result<(), String> {
    let _ = fs::create_dir_all(DIR);
    for _ in 0..2 {
        match fs::OpenOptions::new().write(true).create_new(true).open(LOCK) {
            Ok(_) => {
                let _ = fs::write(LOCK, std::process::id().to_string());
                return Ok(());
            }
            Err(_) => {
                let pid = fs::read_to_string(LOCK).unwrap_or_default();
                let fresh = fs::metadata(LOCK).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() < 2);
                if fresh || (!pid.is_empty() && fs::read_to_string(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.contains("mcp"))) {
                    break;
                }
                let _ = fs::remove_file(LOCK);
            }
        }
    }
    Err("上一次修改还没做完，稍后用 status 看结果".into())
}

fn sh(prog: &str, args: &[&str]) -> bool {
    Command::new(prog).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn uci(cmds: &Value) -> Result<(), String> {
    for c in cmds.as_array().into_iter().flatten() {
        let a: Vec<&str> = c.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        // 删除不存在的选项会报错，不影响结果
        if !sh("uci", &[&["-q"], &a[..]].concat()) && a[0] != "delete" {
            sh("uci", &["-q", "revert", "clashoo"]);
            return Err("设置写入失败，已放弃".into());
        }
    }
    if sh("uci", &["-q", "commit", "clashoo"]) { Ok(()) } else { Err("设置保存失败，可能是存储空间不足".into()) }
}

/// 国内用路由器自己的网络测（会经过 DNS 和 TUN），外网从内核端口测
fn net(port: u16) -> (bool, bool) {
    let h = std::thread::spawn(|| site::fetch("http://www.baidu.com/", None, 6).0 > 0);
    let w = site::fetch("https://www.gstatic.com/generate_204", Some(port), 8).0 > 0;
    (h.join().unwrap_or(false), w)
}

/// 生效可能比一次请求的时限还长，交给独立进程做，请求断了也能做完或还原
fn start(mut job: Value, undoing: bool, cfg: &Config) -> Result<Value, String> {
    lock()?;
    let api = Api::new(cfg);
    let running = api.get("/version").is_ok();
    job["undoing"] = json!(undoing);
    job["state"] = json!("running");
    job["running"] = json!(running);
    if running {
        let (h, w) = net(site::mixed_port(&api, cfg));
        job["home"] = json!(h);
        job["world"] = json!(w);
    }
    let go = || -> Result<(), String> {
        save(JOB, &job)?;
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let c = Command::new(me)
            .arg("mcp-work")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("HOME", "/root")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        fs::write(LOCK, c.id().to_string()).map_err(|e| e.to_string())
    };
    if let Err(e) = go() {
        let _ = fs::remove_file(LOCK);
        return Err(e);
    }
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(35) {
        std::thread::sleep(Duration::from_millis(200));
        let j = self::job();
        if j["state"] == "done" {
            return if j["ok"] == true { Ok(report(&j)) } else { Err(report(&j).to_string()) };
        }
    }
    Ok(json!({ "state": "running", "message": "还在生效，过十几秒用 status 看结果" }))
}

pub fn report(j: &Value) -> Value {
    let mut r = json!({});
    for k in ["state", "what", "undoing", "ok", "message", "network"] {
        if !j[k].is_null() {
            r[k] = j[k].clone();
        }
    }
    r
}

pub fn work() -> ! {
    let mut j = job();
    let r = act(&j);
    j["state"] = json!("done");
    j["ok"] = json!(r.is_ok());
    match r {
        Ok((msg, net)) => {
            j["message"] = json!(msg);
            j["network"] = net;
        }
        Err(e) => j["message"] = json!(e),
    }
    let _ = save(JOB, &j);
    let _ = fs::remove_file(LOCK);
    std::process::exit(0)
}

fn act(j: &Value) -> Result<(&'static str, Value), String> {
    uci(&j["go"])?;
    let mut info = Value::Null;
    let mut msg = "已保存；Clashoo 没在运行，启动后生效";
    if j["running"] == true {
        let bad = match put_live(j) {
            Err(e) => Some(e.to_string()),
            Ok((h, w)) => {
                info = json!({ "domestic": h, "overseas": w });
                msg = "已生效，网络正常";
                if j["home"] == true && !h {
                    Some("改完后国内网站打不开".into())
                } else if j["world"] == true && !w && j["may_lose_world"] != true {
                    Some("改完后外网打不开".into())
                } else {
                    if !h || !w {
                        msg = "已生效；network 里为 false 的那一项暂时打不开，可以用 check_site 再确认";
                    }
                    None
                }
            }
        };
        if let Some(why) = bad {
            uci(&j["back"]).map_err(|e| format!("{why}；还原时出错：{e}"))?;
            return Err(match put_live(j) {
                Ok(_) => format!("{why}，已自动还原成修改前的设置"),
                Err(e) => format!("{why}，设置已还原，但{e}"),
            });
        }
    }
    let mut l = undo_list();
    if j["undoing"] == true {
        l.pop();
    } else {
        l.push(json!({ "what": j["what"], "go": j["go"], "back": j["back"], "restart": j["restart"] }));
        if l.len() > KEEP {
            l.remove(0);
        }
    }
    // 里面可能有用户的规则，只给 root 看
    let _ = save(UNDO, &json!(l));
    let _ = fs::set_permissions(UNDO, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    Ok((msg, info))
}

fn put_live(j: &Value) -> Result<(bool, bool), &'static str> {
    let restart = j["restart"] == true;
    if !sh("/etc/init.d/clashoo", &[if restart { "restart" } else { "reload" }]) && !restart {
        return Err("内核不接受新设置（原因见 read_logs）");
    }
    let t = Instant::now();
    loop {
        let cfg = Config::load("clashoo").map_err(|_| "读不到设置")?;
        let api = Api::new(&cfg);
        if api.get("/version").is_ok() {
            let port = site::mixed_port(&api, &cfg);
            let mut r = (false, false);
            // 刚重载时节点和 DNS 要缓一下；撤销时外网不通虽不算失败，也要多试几次，免得误报
            for i in 0..4 {
                if i > 0 {
                    std::thread::sleep(Duration::from_secs(2));
                }
                let (h, w) = net(port);
                r = (r.0 || h, r.1 || w);
                if (r.0 || j["home"] != true) && (r.1 || j["world"] != true || (j["may_lose_world"] == true && j["undoing"] != true)) {
                    break;
                }
            }
            return Ok(r);
        }
        if t.elapsed() > Duration::from_secs(45) {
            return Err("内核没有启动起来");
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}
