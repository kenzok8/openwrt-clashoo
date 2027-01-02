//! 发给 AI 之前，去掉密码和订阅地址
use crate::uci::Config;

pub const SUB_LIST: &str = "/usr/share/clashbackup/confit_list.conf";

pub struct Mask(Vec<String>);

impl Mask {
    pub fn new(cfg: &Config) -> Mask {
        let mut v: Vec<String> = Vec::new();
        // 其他敏感项（控制接口密钥等）本来就不会输出
        v.extend(["landing", "mcp"].iter().filter_map(|n| cfg.named(n)).flat_map(|s| [s.trimmed("password").to_string(), s.trimmed("token").to_string()]));
        v.extend(cfg.each("authentication").map(|s| s.trimmed("password").to_string()));
        // 每行：名称#地址#类型，地址里也可能有 #
        for l in std::fs::read_to_string(SUB_LIST).unwrap_or_default().lines() {
            v.extend(l.split('#').skip(1).map(|x| x.trim().to_string()).filter(|x| x.contains("://")));
        }
        v.retain(|x| x.len() >= 6);
        // 先换长的，免得短的把长的拆开
        v.sort_by_key(|x| std::cmp::Reverse(x.len()));
        v.dedup();
        Mask(v)
    }

    pub fn apply(&self, text: &str) -> String {
        let mut t = text.to_string();
        for s in &self.0 {
            t = t.replace(s.as_str(), "***");
            // 结果是 JSON 文本，特殊字符会被转义
            let esc = serde_json::to_string(s).unwrap_or_default();
            let esc = esc.trim_matches('"');
            if esc != s {
                t = t.replace(esc, "***");
            }
        }
        urls(&t)
    }
}

/// 网址里的账号和参数常带令牌，只留到路径
fn urls(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    while let Some(i) = rest.find("://") {
        let (a, b) = rest.split_at(i + 3);
        out.push_str(a);
        let end = b.find(|c: char| c.is_whitespace() || "\"'<>\\)，。；".contains(c)).unwrap_or(b.len());
        let (url, tail) = b.split_at(end);
        let host_end = url.find(['/', '?', '#']).unwrap_or(url.len());
        let (host, path) = url.split_at(host_end);
        match host.rsplit_once('@') {
            Some((_, h)) => {
                out.push_str("***@");
                out.push_str(h);
            }
            None => out.push_str(host),
        }
        match path.find(['?', '#']) {
            Some(q) => {
                out.push_str(&path[..q]);
                out.push_str("?***");
            }
            None => out.push_str(path),
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod t {
    #[test]
    fn mask() {
        let m = super::Mask(vec!["https://a.com/s/abc#x".into(), "pa\"ss".into()]);
        assert_eq!(m.apply(r#"{"a":"https://a.com/s/abc#x","b":"pa\"ss"}"#), r#"{"a":"***","b":"***"}"#);
        assert_eq!(super::urls("x socks5://u:p@h:1 y https://b.com/p?token=1 z"), "x socks5://***@h:1 y https://b.com/p?*** z");
        assert_eq!(super::urls("下载 https://b.com/p。好"), "下载 https://b.com/p。好");
    }
}
