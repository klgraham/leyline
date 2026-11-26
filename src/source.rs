use std::sync::LazyLock;

use regex::bytes::Regex;
use tree_sitter::{Node, Parser};

use crate::SourceFile;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    Python,
    JavaScript,
}

impl Language {
    pub(crate) fn for_path(path: &str) -> Option<Self> {
        match path.rsplit_once('.')?.1 {
            "py" => Some(Self::Python),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            _ => None,
        }
    }
}

pub(crate) struct Parsers {
    python: Parser,
    javascript: Parser,
}

pub(crate) enum SourceText {
    SameAsParsed,
    Original(String),
    Undecodable,
}

impl SourceFile {
    pub(crate) fn decoded_source(&self) -> Option<&str> {
        match &self.source {
            SourceText::SameAsParsed => Some(&self.text),
            SourceText::Original(text) => Some(text),
            SourceText::Undecodable => None,
        }
    }
}

impl Parsers {
    pub(crate) fn new() -> Self {
        let mut python = Parser::new();
        python
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("compatible Python grammar");
        let mut javascript = Parser::new();
        javascript
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .expect("compatible JavaScript grammar");
        Self { python, javascript }
    }

    pub(crate) fn parse(
        &mut self,
        language: Language,
        source: &[u8],
        sha256: String,
    ) -> SourceFile {
        let text = match decode(language, source) {
            Ok(text) => text,
            Err(error) => {
                return SourceFile {
                    text: String::new(),
                    tree: None,
                    error: Some(error),
                    sha256,
                    source: SourceText::Undecodable,
                };
            }
        };
        // Tree-sitter counts LF line breaks. Keep the original text for the source endpoint.
        let (text, source) = if text.contains('\r') {
            (
                text.replace("\r\n", "\n").replace('\r', "\n"),
                SourceText::Original(text),
            )
        } else {
            (text, SourceText::SameAsParsed)
        };

        let parser = match language {
            Language::Python => &mut self.python,
            Language::JavaScript => &mut self.javascript,
        };
        let (tree, error) = if language == Language::Python && text.contains('\0') {
            (None, Some("Source code contains a null byte".to_owned()))
        } else {
            match parser.parse(&text, None) {
                Some(tree) if tree.root_node().has_error() => {
                    let issue = syntax_error(tree.root_node()).start_position();
                    let message = format!(
                        "Invalid syntax at line {}, column {}",
                        issue.row + 1,
                        issue.column + 1
                    );
                    (None, Some(message))
                }
                Some(tree) => {
                    let error = if language == Language::Python {
                        crate::python::suite_error(&text, &tree)
                    } else {
                        None
                    };
                    (error.is_none().then_some(tree), error)
                }
                None => (
                    None,
                    Some("Parser did not produce a syntax tree".to_owned()),
                ),
            }
        };
        SourceFile {
            text,
            tree,
            error,
            sha256,
            source,
        }
    }
}

fn syntax_error(mut node: Node<'_>) -> Node<'_> {
    while !node.is_missing() && !node.is_error() {
        let mut cursor = node.walk();
        let Some(child) = node.children(&mut cursor).find(Node::has_error) else {
            break;
        };
        node = child;
    }
    node
}

fn decode(language: Language, source: &[u8]) -> Result<String, String> {
    const BOM: &[u8] = b"\xef\xbb\xbf";
    let bytes = source.strip_prefix(BOM).unwrap_or(source);
    let encoding = match language {
        Language::Python => python_encoding(bytes).unwrap_or_else(|| "utf-8".to_owned()),
        Language::JavaScript => "utf-8".to_owned(),
    };
    if source.starts_with(BOM) && encoding != "utf-8" {
        return Err("UTF-8 BOM conflicts with the encoding declaration".to_owned());
    }
    match encoding.as_str() {
        "latin-1" => Ok(bytes.iter().copied().map(char::from).collect()),
        "ascii" | "us-ascii" if !bytes.is_ascii() => Err("Invalid ASCII source".to_owned()),
        "utf-8" | "ascii" | "us-ascii" => std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|error| format!("Invalid UTF-8 source: {error}")),
        name => {
            let codec = encoding_rs::Encoding::for_label_no_replacement(name.as_bytes())
                .filter(|codec| codec.is_ascii_compatible())
                .ok_or_else(|| format!("Unsupported source encoding {name}"))?;
            codec
                .decode_without_bom_handling_and_without_replacement(bytes)
                .map(|text| text.into_owned())
                .ok_or_else(|| format!("Invalid {name} source"))
        }
    }
}

fn python_encoding(mut bytes: &[u8]) -> Option<String> {
    static COOKIE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[\t\x0c ]*#(?-u:.)*?coding[:=][\t ]*([-_.a-zA-Z0-9]+)")
            .expect("encoding declaration pattern")
    });

    for _ in 0..2 {
        let end = bytes
            .iter()
            .position(|&byte| matches!(byte, b'\n' | b'\r'))
            .unwrap_or(bytes.len());
        let (line, rest) = bytes.split_at(end);
        bytes = rest
            .strip_prefix(b"\r\n")
            .unwrap_or_else(|| rest.get(1..).unwrap_or_default());
        if let Some(cookie) = COOKIE.captures(line).and_then(|matched| matched.get(1)) {
            let name = std::str::from_utf8(cookie.as_bytes()).expect("ASCII declaration");
            let name = name.to_ascii_lowercase().replace('_', "-");
            if name == "utf8" || name == "utf-8" || name.starts_with("utf-8-") {
                return Some("utf-8".to_owned());
            }
            let latin1 = ["latin-1", "iso-8859-1", "iso-latin-1"];
            if matches!(name.as_str(), "latin1" | "iso8859-1" | "l1" | "cp819")
                || latin1.iter().any(|prefix| {
                    name.strip_prefix(prefix)
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
                })
            {
                return Some("latin-1".to_owned());
            }
            return Some(name);
        }
        let start = line
            .iter()
            .copied()
            .find(|byte| !matches!(byte, b' ' | b'\t' | b'\x0c'));
        if start.is_some_and(|byte| byte != b'#') {
            break;
        }
    }
    None
}
