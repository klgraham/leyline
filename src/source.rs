use std::sync::{Arc, LazyLock};

use regex::bytes::Regex;
use tree_sitter::{Node, Parser};

use crate::SourceFile;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    Python,
    JavaScript,
    Ruby,
    TypeScript,
    Tsx,
    Rust,
    Go,
    Zig,
}

impl Language {
    pub(crate) fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::Python => tree_sitter_python::LANGUAGE,
            Self::JavaScript => tree_sitter_javascript::LANGUAGE,
            Self::Ruby => tree_sitter_ruby::LANGUAGE,
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX,
            Self::Rust => tree_sitter_rust::LANGUAGE,
            Self::Zig => tree_sitter_zig::LANGUAGE,
            Self::Go => tree_sitter_go::LANGUAGE,
        }
        .into()
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::JavaScript => "javascript",
            Self::Ruby => "ruby",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::Go => "go",
            Self::Rust => "rust",
            Self::Zig => "zig",
        }
    }
    pub(crate) fn for_path(path: &str) -> Option<Self> {
        let name = path.rsplit('/').next()?;
        match name.rsplit_once('.').map(|(_, extension)| extension) {
            Some("py") => Some(Self::Python),
            Some("js" | "jsx" | "mjs" | "cjs") => Some(Self::JavaScript),
            Some("rb" | "rake" | "gemspec") => Some(Self::Ruby),
            Some("ts" | "cts" | "mts") => Some(Self::TypeScript),
            Some("tsx") => Some(Self::Tsx),
            Some("rs") => Some(Self::Rust),
            Some("go") => Some(Self::Go),
            Some("zig") => Some(Self::Zig),
            None if matches!(name, "Gemfile" | "Rakefile") => Some(Self::Ruby),
            _ => None,
        }
    }
}

pub(crate) struct Parsers {
    python: Parser,
    javascript: Parser,
    ruby: Parser,
    typescript: Parser,
    tsx: Parser,
    rust: Parser,
    go: Parser,
    zig: Parser,
}

#[derive(Clone)]
pub(crate) enum SourceText {
    SameAsParsed,
    Original(Arc<str>),
    Undecodable,
}

impl SourceFile {
    pub(crate) fn decoded_source(&self) -> Option<&Arc<str>> {
        match &self.source {
            SourceText::SameAsParsed => Some(&self.text),
            SourceText::Original(text) => Some(text),
            SourceText::Undecodable => None,
        }
    }
}

impl Parsers {
    pub(crate) fn new() -> Self {
        fn parser(language: Language) -> Parser {
            let mut parser = Parser::new();
            parser
                .set_language(&language.grammar())
                .expect("compatible grammar");
            parser
        }
        Self {
            python: parser(Language::Python),
            javascript: parser(Language::JavaScript),
            ruby: parser(Language::Ruby),
            typescript: parser(Language::TypeScript),
            tsx: parser(Language::Tsx),
            rust: parser(Language::Rust),
            go: parser(Language::Go),
            zig: parser(Language::Zig),
        }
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
                    text: Arc::from(""),
                    tree: None,
                    go: None,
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
                SourceText::Original(Arc::from(text)),
            )
        } else {
            (text, SourceText::SameAsParsed)
        };

        let parser = match language {
            Language::Python => &mut self.python,
            Language::JavaScript => &mut self.javascript,
            Language::Ruby => &mut self.ruby,
            Language::TypeScript => &mut self.typescript,
            Language::Tsx => &mut self.tsx,
            Language::Rust => &mut self.rust,
            Language::Go => &mut self.go,
            Language::Zig => &mut self.zig,
        };
        let (mut tree, error) = if language == Language::Python && text.contains('\0') {
            (None, Some("Source code contains a null byte".to_owned()))
        } else {
            let tree = parser.parse(&text, None).map(|tree| {
                if language == Language::Go && tree.root_node().has_error() {
                    return go_expression_new(parser, &text, &tree).unwrap_or(tree);
                }
                tree
            });
            match tree {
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
                    let error = (language != Language::Go)
                        .then(|| nesting_error(tree.root_node()))
                        .flatten()
                        .or_else(|| {
                            (language == Language::Python)
                                .then(|| crate::python::suite_error(&text, &tree))
                                .flatten()
                        });
                    (error.is_none().then_some(tree), error)
                }
                None => (
                    None,
                    Some("Parser did not produce a syntax tree".to_owned()),
                ),
            }
        };
        let go = if language == Language::Go {
            tree.take().map(|tree| {
                Arc::new(crate::native::GoFile::extract(
                    &text,
                    crate::syntax::Node::Live(tree.root_node()),
                ))
            })
        } else {
            None
        };
        SourceFile {
            text: Arc::from(text),
            tree,
            go,
            error,
            sha256,
            source,
        }
    }
}

// Analysis visitors use the thread stack. Check structural depth iteratively
// so one deeply nested generated expression cannot stop the rest of the scan.
fn nesting_error(root: Node<'_>) -> Option<String> {
    const MAX_DEPTH: u32 = 256;
    let mut cursor = root.walk();
    loop {
        if cursor.depth() > MAX_DEPTH {
            let line = cursor.node().start_position().row + 1;
            return Some(format!(
                "Syntax nesting exceeds {MAX_DEPTH} levels at line {line}"
            ));
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

// Go 1.26 permits new(expr). The bundled grammar still gives new a special
// type-only argument rule. On a failed parse, retry just the unparsed calls
// using the grammar's ordinary call rule. Equal-width tokens preserve every
// source offset; names and signatures are always read from the original text.
fn go_expression_new(
    parser: &mut Parser,
    text: &str,
    original: &tree_sitter::Tree,
) -> Option<tree_sitter::Tree> {
    if !text.contains("new") {
        return None;
    }
    let mut retry = None;
    let mut input = text.as_bytes().to_vec();
    // An earlier bad parse can swallow another call as part of a string.
    // Revisit its tokens once the first correction exposes it.
    for _ in 0..3 {
        let tree = retry.as_ref().unwrap_or(original);
        let mut changed = false;
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.kind() == "identifier" && &input[node.byte_range()] == b"new" {
                let valid_call = node.parent().is_some_and(|parent| {
                    parent.kind() == "call_expression" && !parent.has_error()
                });
                if !valid_call && text[node.end_byte()..].trim_start().starts_with('(') {
                    input[node.byte_range()].copy_from_slice(b"fn_");
                    changed = true;
                }
            }
            pending.extend(node.named_children(&mut node.walk()));
        }
        if !changed {
            break;
        }
        let next = parser.parse(&input, None)?;
        if !next.root_node().has_error() {
            return Some(next);
        }
        retry = Some(next);
    }
    None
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
        _ => "utf-8".to_owned(),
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
