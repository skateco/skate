use handlebars::{Handlebars, JsonRender, handlebars_helper};
use serde_json::Value;

pub fn new<'reg>() -> Handlebars<'reg> {
    let mut handlebars = handlebars::Handlebars::new();
    handlebars.register_helper("join", Box::new(join));
    handlebars.register_helper("default", Box::new(default));
    handlebars
}

/// A registry for rendering systemd unit and timer files.
/// Every `{{value}}` goes through `systemd_escape` instead of HTML escaping.
pub fn new_systemd<'reg>() -> Handlebars<'reg> {
    let mut handlebars = new();
    handlebars.set_strict_mode(true);
    handlebars.register_escape_fn(systemd_escape);
    handlebars
}

/// Escapes a value for use inside a systemd unit file setting, including `ExecStart=`.
///
/// - control characters (newline, carriage return, NUL, ...) become `\xNN`, so a value
///   can never end the current line and start a new directive
/// - `\` is doubled, so a value can't escape the next character or continue the line
/// - `%` becomes `%%`, so a value can't expand unit specifiers
/// - `$` becomes `$$`, so a value can't expand environment variables in `ExecStart=`
/// - `"`, `'` and `;` are backslash-escaped, so a value can't open a quoted word or
///   start a second command in `ExecStart=`
///
/// Whitespace other than control characters is kept, because some values (descriptions,
/// `OnCalendar=` schedules) legitimately contain spaces. Names are validated separately
/// so that they never contain whitespace.
pub fn systemd_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            ';' => out.push_str("\\;"),
            c if c.is_control() => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("\\x{:02x}", b));
                }
            }
            c => out.push(c),
        }
    }
    out
}

handlebars_helper!(join: |{sep:str=","}, *args|
                   args.iter().map(|a| a.render()).collect::<Vec<String>>().join(sep)
);

// returns the default if the value is empty
handlebars_helper!(default: |value: Value, def: Value|
    if value.is_null() { def } else { value }
);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn systemd_escape_neutralises_line_breaks() {
        assert_eq!(
            systemd_escape("foo\nExecStartPre=/bin/sh"),
            "foo\\x0aExecStartPre=/bin/sh"
        );
        assert_eq!(systemd_escape("a\r\nb"), "a\\x0d\\x0ab");
        assert_eq!(systemd_escape("a\0b"), "a\\x00b");
        assert_eq!(systemd_escape("a\u{85}b"), "a\\xc2\\x85b");
    }

    #[test]
    fn systemd_escape_specifiers_and_quoting() {
        assert_eq!(systemd_escape("100%n"), "100%%n");
        assert_eq!(systemd_escape("$HOME ${X}"), "$$HOME $${X}");
        assert_eq!(systemd_escape(r#"a"b'c"#), r#"a\"b\'c"#);
        assert_eq!(systemd_escape("a ; b"), "a \\; b");
        assert_eq!(systemd_escape("trailing\\"), "trailing\\\\");
    }

    #[test]
    fn systemd_escape_keeps_plain_values() {
        assert_eq!(
            systemd_escape("*-*-* 0/2:00:00 Europe/Dublin"),
            "*-*-* 0/2:00:00 Europe/Dublin"
        );
        assert_eq!(systemd_escape("web.default Job"), "web.default Job");
    }

    #[test]
    fn new_systemd_does_not_html_escape() {
        let mut hb = new_systemd();
        hb.register_template_string("t", "X={{v}}").unwrap();
        let out = hb.render("t", &json!({"v": "<a>&b\nY=1"})).unwrap();
        assert_eq!(out, "X=<a>&b\\x0aY=1");
    }

    fn render_ingress(port: u16, annotations: Value) -> String {
        let mut hb = new();
        hb.register_template_string(
            "service",
            include_str!("../../images/nginx-ingress/service.conf.tmpl"),
        )
        .unwrap();
        let ingress = json!({
            "port": port,
            "metadata": {"name": "web", "annotations": annotations},
            "spec": {"rules": [{
                "host": "web.example.com",
                "http": {"paths": [{
                    "path": "/",
                    "pathType": "Prefix",
                    "backend": {"service": {"name": "web.default", "port": {"number": 80}}}
                }]}
            }]}
        });
        hb.render("service", &ingress).unwrap()
    }

    #[test]
    fn ingress_proxy_body_size_annotation_sets_client_max_body_size() {
        let out = render_ingress(
            443,
            json!({"nginx.ingress.kubernetes.io/proxy-body-size": "512m"}),
        );
        assert!(out.contains("client_max_body_size 512m;"), "{out}");
        assert!(!out.contains("client_max_body_size 5M;"), "{out}");
    }

    #[test]
    fn ingress_body_size_defaults_to_5m() {
        let out = render_ingress(443, json!({}));
        assert!(out.contains("client_max_body_size 5M;"), "{out}");
    }

    #[test]
    fn ingress_ssl_redirect_false_proxies_on_port_80() {
        let out = render_ingress(
            80,
            json!({"nginx.ingress.kubernetes.io/ssl-redirect": "false"}),
        );
        assert!(!out.contains("return 301"), "{out}");
        assert!(
            out.contains("set $upstream http://web.default.svc.cluster.skate:80;"),
            "{out}"
        );
    }
}
