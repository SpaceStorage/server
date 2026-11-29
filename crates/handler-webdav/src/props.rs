//! Live-property model, dead-property `dav:<ns>:<name>` mapping, and the
//! `PROPFIND`/`PROPPATCH` XML parsing (022 T030/T031/T032).
//!
//! Live properties are computed on demand from the object layer and are
//! protected from `PROPPATCH`; dead properties live in object `user_meta`
//! (US2; FR-031/FR-032; research R10).

use quick_xml::NsReader;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use spacestorage_handler_s3::object_layer::{http_date, iso8601};

use crate::xml::{
    OutProp, OutResponse, PropName, SPACESTORAGE_NS, escape, supported_lock_xml,
};

/// The `DAV:` namespace URI used by RFC 4918 request bodies.
pub const DAV_NS: &str = "DAV:";

/// Object user-metadata key prefix for a stored dead property (FR-032).
pub const DEAD_PROP_PREFIX: &str = "dav:";

/// Value of the `{urn:spacestorage}created-via` live property for this dialect.
pub const CREATED_VIA: &str = "webdav";

/// Build the object `user_meta` storage key for a dead property
/// (`dav:<ns>:<name>`).
pub fn dead_prop_key(namespace_uri: &str, local_name: &str) -> String {
    format!("{DEAD_PROP_PREFIX}{namespace_uri}:{local_name}")
}

/// Parse a stored dead-property key back into `(namespace_uri, local_name)`.
pub fn parse_dead_prop_key(key: &str) -> Option<(String, String)> {
    let rest = key.strip_prefix(DEAD_PROP_PREFIX)?;
    let (ns, name) = rest.rsplit_once(':')?;
    if name.is_empty() {
        return None;
    }
    Some((ns.to_string(), name.to_string()))
}

/// The `PROPFIND` selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// `<D:allprop/>` (or an absent/empty body).
    AllProp,
    /// `<D:propname/>`.
    PropName,
    /// A named `<D:prop>` list.
    Named(Vec<PropName>),
}

/// One live/dead property carrying its `PROPFIND` href and the values the object
/// layer reports for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub href: String,
    pub is_collection: bool,
    pub display_name: String,
    /// `getetag` (with quotes, exactly as S3 emits it).
    pub etag: Option<String>,
    pub content_length: Option<u64>,
    pub content_type: Option<String>,
    /// Unix seconds of `Last-Modified`.
    pub last_modified: Option<u64>,
    /// `{urn:spacestorage}type` — the container model machine name.
    pub container_type: Option<String>,
    /// Dead properties present on the resource (`<ns>:<name>` → inner XML).
    pub dead: Vec<(PropName, String)>,
    /// `lockdiscovery` inner XML; empty when no active lock (US3).
    pub lockdiscovery_xml: String,
}

impl Target {
    /// Every present live property with a value derived from the object layer.
    pub fn live_props(&self) -> Vec<OutProp> {
        let mut v = Vec::new();
        v.push(OutProp::value(
            PropName::dav("displayname"),
            escape(&self.display_name),
        ));
        if self.is_collection {
            v.push(OutProp::value(PropName::dav("resourcetype"), "<D:collection/>"));
        } else {
            v.push(OutProp::empty(PropName::dav("resourcetype")));
        }
        if let Some(len) = self.content_length {
            v.push(OutProp::value(
                PropName::dav("getcontentlength"),
                len.to_string(),
            ));
        }
        if let Some(ct) = &self.content_type {
            v.push(OutProp::value(
                PropName::dav("getcontenttype"),
                escape(ct),
            ));
        }
        if let Some(lm) = self.last_modified {
            v.push(OutProp::value(
                PropName::dav("getlastmodified"),
                http_date(lm),
            ));
            v.push(OutProp::value(PropName::dav("creationdate"), iso8601(lm)));
        }
        if let Some(etag) = &self.etag {
            v.push(OutProp::value(PropName::dav("getetag"), escape(etag)));
        }
        v.push(OutProp::value(
            PropName::dav("supportedlock"),
            supported_lock_xml(),
        ));
        v.push(OutProp::value(
            PropName::dav("lockdiscovery"),
            self.lockdiscovery_xml.clone(),
        ));
        if self.is_collection {
            v.push(OutProp::value(
                PropName::dav("quota-available-bytes"),
                "-1",
            ));
            v.push(OutProp::value(PropName::dav("quota-used-bytes"), "-1"));
        }
        if let Some(t) = &self.container_type {
            v.push(OutProp::value(PropName::spacestorage("type"), escape(t)));
        }
        v.push(OutProp::value(
            PropName::spacestorage("created-via"),
            CREATED_VIA,
        ));
        v
    }

    fn dead_props(&self) -> Vec<OutProp> {
        self.dead
            .iter()
            .map(|(name, inner)| OutProp::value(name.clone(), inner.clone()))
            .collect()
    }

    /// The protected live-property set that `PROPPATCH` MUST refuse.
    pub fn protected() -> Vec<PropName> {
        vec![
            PropName::dav("displayname"),
            PropName::dav("getcontentlength"),
            PropName::dav("getcontenttype"),
            PropName::dav("getlastmodified"),
            PropName::dav("getetag"),
            PropName::dav("creationdate"),
            PropName::dav("resourcetype"),
            PropName::dav("supportedlock"),
            PropName::dav("lockdiscovery"),
            PropName::dav("quota-available-bytes"),
            PropName::dav("quota-used-bytes"),
            PropName::spacestorage("type"),
            PropName::spacestorage("created-via"),
        ]
    }

    /// Build the `<D:response>` for the given selector.
    pub fn response(&self, selector: &Selector) -> OutResponse {
        let live = self.live_props();
        let dead = self.dead_props();
        match selector {
            Selector::AllProp => {
                let mut props = live;
                props.extend(dead);
                OutResponse::new(self.href.clone()).propstat(200, props)
            }
            Selector::PropName => {
                let mut names: Vec<PropName> =
                    live.iter().map(|p| p.name.clone()).collect();
                names.extend(dead.iter().map(|p| p.name.clone()));
                let props = names.into_iter().map(OutProp::empty).collect();
                OutResponse::new(self.href.clone()).propstat(200, props)
            }
            Selector::Named(names) => {
                let mut present: Vec<OutProp> = Vec::new();
                let mut missing: Vec<OutProp> = Vec::new();
                for name in names {
                    if let Some(p) = live.iter().find(|p| &p.name == name) {
                        present.push(p.clone());
                    } else if let Some(p) = dead.iter().find(|p| &p.name == name) {
                        present.push(p.clone());
                    } else {
                        missing.push(OutProp::empty(name.clone()));
                    }
                }
                let mut response = OutResponse::new(self.href.clone());
                if !present.is_empty() {
                    response = response.propstat(200, present);
                }
                if !missing.is_empty() {
                    response = response.propstat(404, missing);
                }
                response
            }
        }
    }
}

/// Parse a `PROPFIND` body into a [`Selector`]. An absent/empty body is
/// `allprop` per RFC 4918.
pub fn parse_selector(body: &[u8]) -> Result<Selector, String> {
    if body.is_empty() {
        return Ok(Selector::AllProp);
    }
    let xml = String::from_utf8_lossy(body);
    let roots = parse_dom(&xml)?;
    let Some(root) = roots.iter().find(|n| n.ns == DAV_NS && n.local == "propfind") else {
        return Ok(Selector::AllProp);
    };
    if find_child(root, DAV_NS, "propname").is_some() {
        return Ok(Selector::PropName);
    }
    if let Some(prop) = find_child(root, DAV_NS, "prop") {
        let names = prop
            .children
            .iter()
            .map(|c| PropName::new(c.ns.clone(), c.local.clone()))
            .collect();
        return Ok(Selector::Named(names));
    }
    Ok(Selector::AllProp)
}

/// One `PROPPATCH` instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOp {
    /// `<D:set>` — set the property to the given inner XML.
    Set(PropName, String),
    /// `<D:remove>` — remove the property.
    Remove(PropName),
}

/// Parse a `PROPPATCH` `<D:propertyupdate>` body into ordered operations.
pub fn parse_proppatch(body: &[u8]) -> Result<Vec<PatchOp>, String> {
    let xml = String::from_utf8_lossy(body);
    let roots = parse_dom(&xml)?;
    let root = roots
        .iter()
        .find(|n| n.ns == DAV_NS && n.local == "propertyupdate")
        .ok_or("missing DAV:propertyupdate")?;
    let mut ops = Vec::new();
    for c in &root.children {
        if c.ns != DAV_NS {
            continue;
        }
        match c.local.as_str() {
            "set" => {
                if let Some(prop) = find_child(c, DAV_NS, "prop") {
                    for p in &prop.children {
                        let name = PropName::new(p.ns.clone(), p.local.clone());
                        ops.push(PatchOp::Set(name, inner_xml(p)));
                    }
                }
            }
            "remove" => {
                if let Some(prop) = find_child(c, DAV_NS, "prop") {
                    for p in &prop.children {
                        ops.push(PatchOp::Remove(PropName::new(
                            p.ns.clone(),
                            p.local.clone(),
                        )));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(ops)
}

/// An RFC 5689 extended `MKCOL` body: an optional requested container type and
/// any dead properties set at creation (022 T068; US9 sc.4/Edge Cases).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtendedMkcol {
    /// `{urn:spacestorage}type` text (e.g. `kv`), when present.
    pub type_name: Option<String>,
    /// Dead properties to store on the new collection (`dav:<ns>:<name>`).
    pub dead: Vec<(PropName, String)>,
}

/// Parse an extended `MKCOL` body. `Ok(None)` when the body is empty (a plain
/// `MKCOL`). A non-empty body that is not a `<DAV:mkcol>` document, or that is
/// malformed XML, is refused so **no** container is created (US9 Edge Cases).
pub fn parse_extended_mkcol(body: &[u8]) -> Result<Option<ExtendedMkcol>, String> {
    if body.is_empty() {
        return Ok(None);
    }
    let xml = String::from_utf8_lossy(body);
    let roots = parse_dom(&xml)?;
    let root = roots
        .iter()
        .find(|n| n.ns == DAV_NS && n.local == "mkcol")
        .ok_or("missing DAV:mkcol")?;
    let mut out = ExtendedMkcol::default();
    if let Some(t) = find_descendant(root, SPACESTORAGE_NS, "type") {
        let name = t.text.trim().to_string();
        if !name.is_empty() {
            out.type_name = Some(name);
        }
    }
    // `DAV:set/DAV:prop/*` beyond the `resourcetype`/`type` wrappers are dead
    // properties set at creation, mirroring `PROPPATCH` (RFC 5689 §3).
    for set in root
        .children
        .iter()
        .filter(|c| c.ns == DAV_NS && c.local == "set")
    {
        let Some(prop) = find_child(set, DAV_NS, "prop") else {
            continue;
        };
        for p in &prop.children {
            if p.ns == DAV_NS && p.local == "resourcetype" {
                continue;
            }
            if p.ns == SPACESTORAGE_NS && p.local == "type" {
                continue;
            }
            out.dead
                .push((PropName::new(p.ns.clone(), p.local.clone()), inner_xml(p)));
        }
    }
    Ok(Some(out))
}

fn find_descendant<'a>(n: &'a Node, ns: &str, local: &str) -> Option<&'a Node> {
    if n.ns == ns && n.local == local {
        return Some(n);
    }
    n.children.iter().find_map(|c| find_descendant(c, ns, local))
}

// --- minimal namespace-aware DOM --------------------------------------------

#[derive(Debug, Clone, Default)]
pub(crate) struct Node {
    pub(crate) ns: String,
    pub(crate) local: String,
    pub(crate) text: String,
    /// Attribute `(local-name, unescaped-value)` pairs (022 T067/T068: the
    /// `REPORT` `<spacestorage:op name="…">` and extended `MKCOL` bodies).
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) children: Vec<Node>,
}

/// The unescaped value of an attribute by (case-insensitive) local name.
pub(crate) fn attr<'a>(n: &'a Node, name: &str) -> Option<&'a str> {
    n.attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Collect `(local-name, value)` pairs from a start/empty element, ignoring any
/// namespace prefix (the attributes this module reads are unqualified).
fn node_attrs(e: &quick_xml::events::BytesStart) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for a in e.attributes().flatten() {
        let raw = String::from_utf8_lossy(a.key.as_ref()).into_owned();
        let local = raw.rsplit(':').next().unwrap_or(&raw).to_string();
        let value = a
            .unescape_value()
            .map(|v| v.into_owned())
            .unwrap_or_default();
        out.push((local, value));
    }
    out
}

pub(crate) fn parse_dom(xml: &str) -> Result<Vec<Node>, String> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<Node> = Vec::new();
    let mut roots: Vec<Node> = Vec::new();
    loop {
        let (resolve, ev) = reader
            .read_resolved_event()
            .map_err(|e| e.to_string())?;
        match ev {
            Event::Start(e) => {
                let (ns, local) = qname(resolve, e.name().as_ref());
                let attrs = node_attrs(&e);
                stack.push(Node {
                    ns,
                    local,
                    attrs,
                    ..Default::default()
                });
            }
            Event::Empty(e) => {
                let (ns, local) = qname(resolve, e.name().as_ref());
                let attrs = node_attrs(&e);
                push(&mut stack, &mut roots, Node {
                    ns,
                    local,
                    attrs,
                    ..Default::default()
                });
            }
            Event::Text(e) => {
                let t = e.unescape().map_err(|e| e.to_string())?;
                if let Some(n) = stack.last_mut() {
                    n.text.push_str(&t);
                }
            }
            Event::CData(e) => {
                if let Some(n) = stack.last_mut() {
                    n.text.push_str(&String::from_utf8_lossy(&e));
                }
            }
            Event::End(_) => {
                if let Some(node) = stack.pop() {
                    push(&mut stack, &mut roots, node);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(roots)
}

fn push(stack: &mut Vec<Node>, roots: &mut Vec<Node>, node: Node) {
    match stack.last_mut() {
        Some(parent) => parent.children.push(node),
        None => roots.push(node),
    }
}

fn qname(resolve: ResolveResult, raw: &[u8]) -> (String, String) {
    let ns = match resolve {
        ResolveResult::Bound(n) => String::from_utf8_lossy(n.as_ref()).into_owned(),
        _ => String::new(),
    };
    let raw = String::from_utf8_lossy(raw);
    let local = raw.rsplit(':').next().unwrap_or(&raw).to_string();
    (ns, local)
}

pub(crate) fn find_child<'a>(n: &'a Node, ns: &str, local: &str) -> Option<&'a Node> {
    n.children.iter().find(|c| c.ns == ns && c.local == local)
}

/// Reconstruct the inner XML of a property node so it round-trips through a
/// later `PROPFIND` (dead properties are stored verbatim, RFC 4918 §4).
pub(crate) fn inner_xml(n: &Node) -> String {
    if n.children.is_empty() {
        return escape(&n.text);
    }
    let mut s = String::new();
    for c in &n.children {
        s.push_str(&serialize_node(c));
    }
    s
}

fn serialize_node(n: &Node) -> String {
    if n.ns == DAV_NS {
        return format!("<D:{}>{}</D:{}>", n.local, inner_xml(n), n.local);
    }
    if n.ns == SPACESTORAGE_NS {
        return format!("<S:{}>{}</S:{}>", n.local, inner_xml(n), n.local);
    }
    format!(
        "<n:{local} xmlns:n=\"{ns}\">{inner}</n:{local}>",
        local = n.local,
        ns = escape(n.ns.as_str()),
        inner = inner_xml(n),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_prop_key_round_trips() {
        let key = dead_prop_key("urn:z", "author");
        assert_eq!(key, "dav:urn:z:author");
        assert_eq!(
            parse_dead_prop_key(&key),
            Some(("urn:z".to_string(), "author".to_string()))
        );
    }

    #[test]
    fn parses_allprop_and_propname() {
        let all = parse_selector(
            br#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#,
        )
        .unwrap();
        assert_eq!(all, Selector::AllProp);
        let names = parse_selector(
            br#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#,
        )
        .unwrap();
        assert_eq!(names, Selector::PropName);
    }

    #[test]
    fn parses_named_props_with_namespaces() {
        let sel = parse_selector(
            br#"<D:propfind xmlns:D="DAV:" xmlns:Z="urn:z"><D:prop><D:getetag/><Z:author/></D:prop></D:propfind>"#,
        )
        .unwrap();
        match sel {
            Selector::Named(v) => {
                assert!(v.contains(&PropName::dav("getetag")));
                assert!(v.contains(&PropName::new("urn:z", "author")));
            }
            other => panic!("expected named selector, got {other:?}"),
        }
    }

    #[test]
    fn empty_body_is_allprop() {
        assert_eq!(parse_selector(b"").unwrap(), Selector::AllProp);
    }

    #[test]
    fn parses_proppatch_set_and_remove() {
        let ops = parse_proppatch(
            br#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z">
                  <D:set><D:prop><Z:author>me</Z:author></D:prop></D:set>
                  <D:remove><D:prop><Z:author/></D:prop></D:remove>
                </D:propertyupdate>"#,
        )
        .unwrap();
        assert_eq!(
            ops,
            vec![
                PatchOp::Set(PropName::new("urn:z", "author"), "me".to_string()),
                PatchOp::Remove(PropName::new("urn:z", "author")),
            ]
        );
    }

    #[test]
    fn live_props_carry_object_values() {
        let t = Target {
            href: "/c/k".into(),
            is_collection: false,
            display_name: "k".into(),
            etag: Some("\"abc\"".into()),
            content_length: Some(3),
            content_type: Some("text/plain".into()),
            last_modified: Some(1_700_000_000),
            container_type: None,
            dead: vec![],
            lockdiscovery_xml: String::new(),
        };
        let xml = crate::xml::render_multistatus(&[t.response(&Selector::AllProp)]);
        assert!(xml.contains("<D:getcontentlength>3</D:getcontentlength>"));
        assert!(xml.contains("<D:getetag>&quot;abc&quot;</D:getetag>"), "{xml}");
        assert!(xml.contains("<D:resourcetype/>"), "{xml}");
        assert!(xml.contains("<S:created-via>webdav</S:created-via>"), "{xml}");
    }

    #[test]
    fn etag_is_emitted_verbatim_and_independent_of_dead_props() {
        // T056 ETag-identity supplement: the live ETag is the object layer's
        // value, emitted byte-for-byte, and never altered by dead properties
        // (SC-006; FR-023).
        let etag = "\"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"";
        let base = Target {
            href: "/c/k".into(),
            is_collection: false,
            display_name: "k".into(),
            etag: Some(etag.into()),
            content_length: Some(3),
            content_type: Some("text/plain".into()),
            last_modified: Some(1_700_000_000),
            container_type: None,
            dead: vec![],
            lockdiscovery_xml: String::new(),
        };
        let with_dead = Target {
            dead: vec![(PropName::new("urn:z", "author"), "me".into())],
            ..base.clone()
        };
        let expected = format!("<D:getetag>{}</D:getetag>", escape(etag));
        for t in [&base, &with_dead] {
            let xml = crate::xml::render_multistatus(&[t.response(&Selector::AllProp)]);
            assert!(xml.contains(&expected), "ETag must be verbatim in {xml}");
        }
    }
}
