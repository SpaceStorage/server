//! WebDAV XML bodies (022 T023/T031): the `207 Multi-Status` envelope with
//! per-resource `<D:response>`/`<D:propstat>` (`200`/`404`/`403`) plus the
//! `403` precondition bodies (`propfind-finite-depth`, `lock-token-submitted`,
//! `supported-report`).
//!
//! The document is built by hand so the exact wire shape (consumed by stock
//! clients) is deterministic and dependency-light. `DAV:` elements use the `D`
//! prefix, `urn:spacestorage` uses `S`; any other dead-property namespace is
//! declared inline on its element so arbitrary client namespaces round-trip.

/// `DAV:` XML namespace URI used by every core element this module emits.
pub const DAV_NS: &str = "DAV:";

/// `urn:spacestorage` namespace for the two SpaceStorage live properties.
pub const SPACESTORAGE_NS: &str = "urn:spacestorage";

/// `xml:lang`-free multistatus content type (RFC 4918 §13).
pub const MULTISTATUS_CONTENT_TYPE: &str = "application/xml; charset=utf-8";

/// A fully-qualified property name (`namespace URI` + `local name`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PropName {
    pub ns: String,
    pub name: String,
}

impl PropName {
    pub fn dav(name: impl Into<String>) -> Self {
        Self {
            ns: DAV_NS.into(),
            name: name.into(),
        }
    }

    pub fn spacestorage(name: impl Into<String>) -> Self {
        Self {
            ns: SPACESTORAGE_NS.into(),
            name: name.into(),
        }
    }

    pub fn new(ns: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            ns: ns.into(),
            name: name.into(),
        }
    }

    pub fn is_dav(&self) -> bool {
        self.ns == DAV_NS
    }
}

/// One property element inside a `<D:prop>`. `inner` is the serialized inner
/// XML for a value; `None` renders an empty element (a `propname` name entry or
/// a missing/forbidden property).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutProp {
    pub name: PropName,
    pub inner: Option<String>,
}

impl OutProp {
    pub fn value(name: PropName, inner: impl Into<String>) -> Self {
        Self {
            name,
            inner: Some(inner.into()),
        }
    }

    pub fn empty(name: PropName) -> Self {
        Self { name, inner: None }
    }
}

/// One `<D:response>`: a href plus one or more `<D:propstat>` groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutResponse {
    pub href: String,
    pub propstats: Vec<(u16, Vec<OutProp>)>,
}

impl OutResponse {
    pub fn new(href: impl Into<String>) -> Self {
        Self {
            href: href.into(),
            propstats: Vec::new(),
        }
    }

    pub fn propstat(mut self, status: u16, props: Vec<OutProp>) -> Self {
        self.propstats.push((status, props));
        self
    }
}

/// The `207 Multi-Status` document for the given responses.
pub fn render_multistatus(responses: &[OutResponse]) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\" xmlns:S=\"urn:spacestorage\">",
    );
    let mut anon = 0u32;
    for r in responses {
        s.push_str("<D:response>");
        s.push_str(&format!("<D:href>{}</D:href>", escape(&r.href)));
        for (status, props) in &r.propstats {
            s.push_str("<D:propstat><D:prop>");
            for p in props {
                s.push_str(&render_prop(p, &mut anon));
            }
            s.push_str(&format!(
                "</D:prop><D:status>HTTP/1.1 {status} {}</D:status></D:propstat>",
                reason(*status)
            ));
        }
        s.push_str("</D:response>");
    }
    s.push_str("</D:multistatus>");
    s
}

/// The `207 Multi-Status` document for partial multi-resource `COPY`/`MOVE`/
/// `DELETE`: each entry is `<D:response><D:href/><D:status/></D:response>` (no
/// propstat), per RFC 4918 §9.8/§9.9/§9.6 (FR-052).
pub fn render_status_multistatus(responses: &[(String, u16)]) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\" xmlns:S=\"urn:spacestorage\">",
    );
    for (href, status) in responses {
        s.push_str(&format!(
            "<D:response><D:href>{}</D:href><D:status>HTTP/1.1 {status} {}</D:status></D:response>",
            escape(href),
            reason(*status)
        ));
    }
    s.push_str("</D:multistatus>");
    s
}

fn render_prop(p: &OutProp, anon: &mut u32) -> String {
    let (attrs, prefix) = if p.name.is_dav() {
        (String::new(), "D:".to_string())
    } else if p.name.ns == SPACESTORAGE_NS {
        (String::new(), "S:".to_string())
    } else {
        *anon += 1;
        let x = format!("x{anon}");
        (
            format!(" xmlns:{x}=\"{}\"", escape_attr(&p.name.ns)),
            format!("{x}:"),
        )
    };
    let tag = format!("{prefix}{}", p.name.name);
    match &p.inner {
        Some(inner) if !inner.is_empty() => format!("<{tag}{attrs}>{inner}</{tag}>"),
        _ => format!("<{tag}{attrs}/>"),
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        412 => "Precondition Failed",
        423 => "Locked",
        424 => "Failed Dependency",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

/// The `403` body for a `PROPFIND Depth: infinity` over the hard cap (FR-030).
pub fn propfind_finite_depth_error() -> String {
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error xmlns:D=\"DAV:\"><D:propfind-finite-depth/></D:error>".to_string()
}

/// The `423` precondition body for a locked resource written without the token.
pub fn lock_token_submitted_error() -> String {
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error xmlns:D=\"DAV:\"><D:lock-token-submitted/></D:error>".to_string()
}

/// The `403` body naming a `REPORT` that is not a SpaceStorage type operation.
pub fn supported_report_error(report: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error xmlns:D=\"DAV:\"><D:supported-report/><D:report>{}</D:report></D:error>",
        escape(report)
    )
}

/// The `200` `<S:result>` body for a successful SpaceStorage `REPORT` type op:
/// the report/op name, the canonical result `tag`, and the canonical
/// `op-result` — the same shared-stack payload every dialect returns (US9 sc.1).
pub fn render_op_result(op: &str, tag: &str, canonical: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<S:result xmlns:S=\"urn:spacestorage\" name=\"{}\" tag=\"{}\">{}</S:result>",
        escape_attr(op),
        escape_attr(tag),
        escape_text(canonical)
    )
}

/// XML-escape **character data** (element text): only `&`, `<`, `>` need
/// escaping there, so quotes/apostrophes stay literal and a canonical JSON
/// payload reads back verbatim.
pub fn escape_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// The canonical `lockdiscovery` inner XML advertising a lock (RFC 4918 §14.12).
pub fn active_lock_xml(
    token: &str,
    href: &str,
    scope: &str,
    depth: &str,
    owner_xml: &str,
    timeout_seconds: u64,
) -> String {
    let scope_el = match scope {
        "shared" => "<D:shared/>",
        _ => "<D:exclusive/>",
    };
    let depth_el = if depth == "infinity" {
        "<D:depth>infinity</D:depth>"
    } else {
        "<D:depth>0</D:depth>"
    };
    let owner = if owner_xml.is_empty() {
        String::new()
    } else {
        format!("<D:owner>{owner_xml}</D:owner>")
    };
    format!(
        "<D:activelock><D:locktype><D:write/></D:locktype>\
         <D:lockscope>{scope_el}</D:lockscope>{depth_el}\
         <D:timeout>Second-{timeout_seconds}</D:timeout>\
         <D:locktoken><D:href>{token}</D:href></D:locktoken>\
         <D:lockroot><D:href>{href}</D:href></D:lockroot>{owner}</D:activelock>",
        token = escape(token),
        href = escape(href),
    )
}

/// The `supportedlock` inner XML: exclusive + shared write locks (US3 sc.1).
pub fn supported_lock_xml() -> String {
    "<D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>\
     <D:lockentry><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>"
        .to_string()
}

/// XML-escape element text (RFC 4918 bodies are UTF-8; the five predefined
/// entities cover hrefs/display names).
pub fn escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn escape_attr(input: &str) -> String {
    escape(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multistatus_has_envelope_and_statuses() {
        let resp = OutResponse::new("/c/k").propstat(
            200,
            vec![
                OutProp::value(PropName::dav("getcontentlength"), "3"),
                OutProp::value(PropName::dav("getetag"), "\"abc\""),
            ],
        );
        let xml = render_multistatus(&[resp]);
        assert!(xml.starts_with("<?xml"));
        assert!(xml.contains("<D:multistatus xmlns:D=\"DAV:\""));
        assert!(xml.contains("<D:href>/c/k</D:href>"));
        assert!(xml.contains("HTTP/1.1 200 OK"));
        assert!(xml.contains("<D:getcontentlength>3</D:getcontentlength>"));
    }

    #[test]
    fn spacestorage_and_dead_namespaces_render() {
        let resp = OutResponse::new("/c/").propstat(
            200,
            vec![
                OutProp::value(PropName::spacestorage("type"), "object_collection"),
                OutProp::value(PropName::new("urn:z", "author"), "me"),
            ],
        );
        let xml = render_multistatus(&[resp]);
        assert!(xml.contains("<S:type>object_collection</S:type>"), "{xml}");
        assert!(xml.contains("xmlns:x1=\"urn:z\""), "{xml}");
        assert!(xml.contains(">me</x1:author>"), "{xml}");
    }

    #[test]
    fn missing_and_forbidden_propstats_render() {
        let resp = OutResponse::new("/c/k")
            .propstat(200, vec![OutProp::value(PropName::dav("getetag"), "\"x\"")])
            .propstat(404, vec![OutProp::empty(PropName::dav("getcontentlanguage"))])
            .propstat(403, vec![OutProp::empty(PropName::dav("getetag"))]);
        let xml = render_multistatus(&[resp]);
        assert!(xml.contains("HTTP/1.1 404 Not Found"));
        assert!(xml.contains("HTTP/1.1 403 Forbidden"));
        assert!(xml.contains("<D:getcontentlanguage/>"));
    }

    #[test]
    fn finite_depth_error_names_the_condition() {
        assert!(propfind_finite_depth_error().contains("<D:propfind-finite-depth/>"));
        assert!(lock_token_submitted_error().contains("<D:lock-token-submitted/>"));
        assert!(supported_report_error("expand-property").contains("expand-property"));
    }

    #[test]
    fn href_is_escaped() {
        assert_eq!(escape("/a&b"), "/a&amp;b");
    }

    #[test]
    fn multistatus_render_parses_back_round_trip() {
        // T056 supplement: render → re-parse is lossless for an href and a
        // foreign-namespace dead-property value carrying XML metacharacters
        // (escape on the way out, unescape on the way in).
        let resp = OutResponse::new("/c/a&b<c").propstat(
            200,
            vec![
                OutProp::value(PropName::dav("getetag"), "\"e\""),
                OutProp::value(PropName::new("urn:z", "author"), "a &amp; b &lt;c&gt;"),
            ],
        );
        let xml = render_multistatus(&[resp]);
        let roots = crate::props::parse_dom(&xml).expect("re-parse rendered multistatus");
        let ms = &roots[0];
        assert_eq!((ms.ns.as_str(), ms.local.as_str()), ("DAV:", "multistatus"));
        let response = crate::props::find_child(ms, "DAV:", "response").expect("response");
        let href = crate::props::find_child(response, "DAV:", "href").expect("href");
        assert_eq!(href.text, "/c/a&b<c");
        let propstat = crate::props::find_child(response, "DAV:", "propstat").expect("propstat");
        let prop = crate::props::find_child(propstat, "DAV:", "prop").expect("prop");
        let author = crate::props::find_child(prop, "urn:z", "author").expect("author");
        assert_eq!(author.text, "a & b <c>");
    }
}
