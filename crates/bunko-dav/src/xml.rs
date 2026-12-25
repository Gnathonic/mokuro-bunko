//! A tiny namespace-aware XML tree for DAV request bodies, and the escaping helpers the
//! response writers use.
//!
//! Request bodies (PROPFIND, PROPPATCH, LOCK) are small; they are read whole (bounded by
//! the caller) and parsed into [`Element`]s. DTD entities are not expanded (only XML's
//! five predefined ones and character references are), so a hostile body cannot blow up
//! (0.5.2 used `defusedxml`). A body that is not UTF-8 is refused.

use quick_xml::events::{BytesRef, Event};
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

pub const DAV_NS: &str = "DAV:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Namespace URI (`None` when unbound).
    pub ns: Option<String>,
    pub local: String,
    pub children: Vec<Element>,
    pub text: String,
}

impl Element {
    pub fn is(&self, ns: &str, local: &str) -> bool {
        self.ns.as_deref() == Some(ns) && self.local == local
    }

    pub fn is_dav(&self, local: &str) -> bool {
        self.is(DAV_NS, local)
    }

    /// Clark notation `{ns}local` (WsgiDAV's property keys).
    pub fn clark(&self) -> String {
        format!("{{{}}}{}", self.ns.as_deref().unwrap_or(""), self.local)
    }

    /// Serialise with explicit default-namespace declarations (prefix-free and therefore
    /// valid wherever it is embedded).
    pub fn to_xml(&self, out: &mut String) {
        let ns = self.ns.as_deref().unwrap_or("");
        out.push('<');
        out.push_str(&self.local);
        out.push_str(" xmlns=\"");
        out.push_str(&escape_attr(ns));
        out.push('"');
        if self.children.is_empty() && self.text.is_empty() {
            out.push_str("/>");
            return;
        }
        out.push('>');
        out.push_str(&escape_text(&self.text));
        for child in &self.children {
            child.to_xml(out);
        }
        out.push_str("</");
        out.push_str(&self.local);
        out.push('>');
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct XmlError;

/// The deepest an element may nest in a request body (the root is depth 1). DAV bodies
/// nest a few levels (`propertyupdate/set/prop/<property>/<value>`); 256 is libxml2's
/// default limit. The tree is dropped and written out recursively, so without a limit a
/// 1 MiB body of `<a>` (~150k deep) overflows the stack and aborts the whole server.
pub const MAX_DEPTH: usize = 256;

/// Parse a whole document into its root element. Deeper than [`MAX_DEPTH`] is an error.
pub fn parse(body: &[u8]) -> Result<Element, XmlError> {
    let mut reader = NsReader::from_reader(body);
    // quick-xml reports `&amp;` and `&#32;` as events of their own and would trim each
    // piece of text around them; the run as a whole is trimmed instead ([`TextRun`]).
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    let mut run = TextRun::default();
    loop {
        let (resolved, event) = reader
            .read_resolved_event_into(&mut buf)
            .map_err(|_| XmlError)?;
        match event {
            Event::Text(text) => {
                run.push_raw(&text);
                buf.clear();
                continue;
            }
            Event::GeneralRef(r) => {
                run.push_ref(&r)?;
                buf.clear();
                continue;
            }
            _ => {}
        }
        // Any other event ends a run of text.
        let t = run.take();
        if let Some(top) = stack.last_mut() {
            top.text.push_str(&t);
        } else if !t.trim().is_empty() {
            return Err(XmlError);
        }
        match event {
            Event::Start(_) | Event::Empty(_) if stack.len() >= MAX_DEPTH => {
                return Err(XmlError);
            }
            Event::Start(start) => {
                let el = element_of(&resolved, start.local_name().as_ref())?;
                stack.push(el);
            }
            Event::Empty(start) => {
                let el = element_of(&resolved, start.local_name().as_ref())?;
                attach(&mut stack, &mut root, el)?;
            }
            Event::End(_) => {
                let el = stack.pop().ok_or(XmlError)?;
                attach(&mut stack, &mut root, el)?;
            }
            Event::CData(data) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&data);
                }
            }
            Event::Eof => break,
            // Declarations, comments, processing instructions, doctype: ignored.
            _ => {}
        }
        buf.clear();
    }
    if !stack.is_empty() {
        return Err(XmlError);
    }
    root.ok_or(XmlError)
}

/// A run of text between two pieces of markup, as one text event held it before
/// quick-xml 0.38: the raw text and its references, trimmed of XML white space at
/// either end. A space written as a reference (`&#32;`) is content and stays.
#[derive(Default)]
struct TextRun {
    text: String,
    /// Where the first reference starts: leading white space is trimmed before it only.
    first_ref: Option<usize>,
    /// Where the last reference ends: trailing white space is trimmed after it only.
    last_ref_end: usize,
}

impl TextRun {
    fn push_raw(&mut self, s: &str) {
        self.text.push_str(s);
    }

    /// A character reference or one of XML's five predefined entities. Any other
    /// entity is one a DTD would have to define, and DTDs are not read: an error.
    fn push_ref(&mut self, r: &BytesRef<'_>) -> Result<(), XmlError> {
        self.first_ref.get_or_insert(self.text.len());
        if r.is_char_ref() {
            let c = r
                .resolve_char_ref()
                .map_err(|_| XmlError)?
                .ok_or(XmlError)?;
            self.text.push(c);
        } else {
            let s = quick_xml::escape::resolve_xml_entity(r).ok_or(XmlError)?;
            self.text.push_str(s);
        }
        self.last_ref_end = self.text.len();
        Ok(())
    }

    fn take(&mut self) -> String {
        let ws = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n');
        let lead_limit = self.first_ref.unwrap_or(self.text.len());
        let start = self.text[..lead_limit]
            .find(|c| !ws(c))
            .unwrap_or(lead_limit);
        let end = self.last_ref_end.max(start);
        let end = end + self.text[end..].trim_end_matches(ws).len();
        let out = self.text[start..end].to_string();
        *self = TextRun::default();
        out
    }
}

fn element_of(resolved: &ResolveResult<'_>, local: &str) -> Result<Element, XmlError> {
    let ns = match resolved {
        ResolveResult::Bound(ns) => Some(ns.as_ref().to_string()),
        ResolveResult::Unbound => None,
        ResolveResult::Unknown(_) => return Err(XmlError),
    };
    Ok(Element {
        ns,
        local: local.to_string(),
        children: Vec::new(),
        text: String::new(),
    })
}

fn attach(stack: &mut [Element], root: &mut Option<Element>, el: Element) -> Result<(), XmlError> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(el);
        Ok(())
    } else if root.is_none() {
        *root = Some(el);
        Ok(())
    } else {
        Err(XmlError)
    }
}

pub fn push_escaped_text(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        out.push_str(rep);
        start = i + 1;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
}

pub fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_escaped_text(&mut out, s);
    out
}

pub fn push_escaped_attr(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        out.push_str(rep);
        start = i + 1;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
}

pub fn escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_escaped_attr(&mut out, s);
    out
}

/// The opening of every multistatus document, byte for byte as WsgiDAV 4.3.5 sends it.
pub const XML_DECLARATION: &str = "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n";
pub const MULTISTATUS_OPEN: &str =
    "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:multistatus xmlns:D=\"DAV:\">";
pub const MULTISTATUS_CLOSE: &str = "</D:multistatus>";

/// Append one opening (or self-closing) property tag directly to `out`.
pub fn push_prop_open_tag(out: &mut String, ns: Option<&str>, local: &str, empty: bool) {
    let end = if empty { " />" } else { ">" };
    match ns {
        Some(DAV_NS) => {
            out.push_str("<D:");
            out.push_str(local);
            out.push_str(end);
        }
        Some(ns) => {
            out.push_str("<ns0:");
            out.push_str(local);
            out.push_str(" xmlns:ns0=\"");
            push_escaped_attr(out, ns);
            out.push('"');
            out.push_str(end);
        }
        None => {
            out.push('<');
            out.push_str(local);
            out.push_str(end);
        }
    }
}

pub fn push_prop_close_tag(out: &mut String, ns: Option<&str>, local: &str) {
    match ns {
        Some(DAV_NS) => {
            out.push_str("</D:");
            out.push_str(local);
            out.push('>');
        }
        Some(_) => {
            out.push_str("</ns0:");
            out.push_str(local);
            out.push('>');
        }
        None => {
            out.push_str("</");
            out.push_str(local);
            out.push('>');
        }
    }
}

/// One property as it appears inside `<D:prop>`: either a `DAV:` element written with the
/// `D:` prefix, or a foreign one with its own namespace declaration.
pub fn prop_open_tag(ns: Option<&str>, local: &str, empty: bool) -> String {
    let mut out = String::with_capacity(local.len() + 8);
    push_prop_open_tag(&mut out, ns, local, empty);
    out
}

#[cfg(test)]
pub fn prop_close_tag(ns: Option<&str>, local: &str) -> String {
    let mut out = String::with_capacity(local.len() + 6);
    push_prop_close_tag(&mut out, ns, local);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_namespaces() {
        let doc = br#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:prop><D:getetag/><x:foo xmlns:x="urn:x">a &amp; b</x:foo></D:prop></D:propfind>"#;
        let root = parse(doc).unwrap();
        assert!(root.is_dav("propfind"));
        let prop = &root.children[0];
        assert!(prop.is_dav("prop"));
        assert!(prop.children[0].is_dav("getetag"));
        assert_eq!(prop.children[1].clark(), "{urn:x}foo");
        assert_eq!(prop.children[1].text, "a & b");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"not xml").is_err());
        assert!(parse(b"<a><b></a>").is_err());
        assert!(parse(b"<a/><b/>").is_err());
        assert!(parse(b"<p:a/>").is_err());
    }

    #[test]
    fn entities_are_not_expanded() {
        let doc = br#"<!DOCTYPE a [<!ENTITY x "boom">]><a>&x;</a>"#;
        assert!(parse(doc).is_err());
        let doc = br#"<!DOCTYPE a [<!ENTITY x "boom"><!ENTITY y "&x;&x;">]><a>&y;</a>"#;
        assert!(parse(doc).is_err());
        assert!(parse(b"<a>&nbsp;</a>").is_err());
        assert!(parse(b"<a>a & b</a>").is_err());
        assert!(parse(b"<a>&#0;</a>").is_err());
    }

    /// Text is trimmed at the ends of each run between two tags, the references in it
    /// included: white space written as a reference is content.
    #[test]
    fn references_keep_the_text_around_them() {
        let text = |doc: &str| parse(doc.as_bytes()).unwrap().text;
        assert_eq!(text("<a> x &amp; y </a>"), "x & y");
        assert_eq!(text("<a>\n &lt;&gt;&quot;&apos; </a>"), "<>\"'");
        assert_eq!(text("<a> &#32;x&#x20; </a>"), " x ");
        assert_eq!(text("<a>&#x41;&#66;\u{e9}</a>"), "AB\u{e9}");
        assert_eq!(text("<a> x <!-- c --> y </a>"), "xy");
        assert_eq!(text("<a> x <![CDATA[ c ]]> y </a>"), "x c y");
        assert_eq!(text("<a>x\r\ny</a>"), "x\r\ny");
    }

    #[test]
    fn a_body_that_is_not_utf8_is_refused() {
        assert!(parse(b"<a>\xff</a>").is_err());
        assert!(parse(b"<a><!-- \xff --></a>").is_err());
        assert!(parse("<a>\u{e9}</a>".as_bytes()).is_ok());
    }

    #[test]
    fn nesting_is_limited_to_max_depth() {
        let nest = |depth: usize, leaf: &str| {
            format!("{}{leaf}{}", "<a>".repeat(depth), "</a>".repeat(depth))
        };
        assert!(parse(nest(MAX_DEPTH, "").as_bytes()).is_ok());
        assert!(parse(nest(MAX_DEPTH + 1, "").as_bytes()).is_err());
        // An empty element counts as a level too.
        assert!(parse(nest(MAX_DEPTH - 1, "<b/>").as_bytes()).is_ok());
        assert!(parse(nest(MAX_DEPTH, "<b/>").as_bytes()).is_err());
    }

    /// A 1 MiB body of `<a>` nests ~150k deep. Built whole and then dropped, that tree
    /// overflowed the stack, which aborts the whole server, not just the request. Run on a
    /// 2 MiB stack, a tokio worker's.
    #[test]
    fn a_deeply_nested_body_is_refused_not_a_crash() {
        let depth = 149_000;
        let body = format!("{}{}", "<a>".repeat(depth), "</a>".repeat(depth));
        assert!(body.len() <= 1024 * 1024);
        let refused = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || parse(body.as_bytes()).is_err())
            .unwrap()
            .join()
            .unwrap();
        assert!(refused);
    }
}
