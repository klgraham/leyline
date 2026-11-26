use std::borrow::Cow;

use tree_sitter::{Node, Parser};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Expr<'a> {
    pub node: Node<'a>,
    source: &'a str,
    line_offset: usize,
}

impl<'a> Expr<'a> {
    pub fn new(node: Node<'a>, source: &'a str) -> Self {
        Self {
            node,
            source,
            line_offset: 0,
        }
    }

    fn child(self, node: Node<'a>) -> Self {
        Self { node, ..self }
    }

    pub fn kind(self) -> &'static str {
        self.node.kind()
    }

    pub fn text(self) -> &'a str {
        &self.source[self.node.byte_range()]
    }

    // Python applies NFKC to identifiers during parsing.
    pub fn identifier(self) -> Cow<'a, str> {
        let text = self.text();
        if text.is_ascii() {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(text.nfkc().collect())
        }
    }

    fn dotted_name(self) -> String {
        self.children()
            .map(Expr::identifier)
            .collect::<Vec<_>>()
            .join(".")
    }

    pub fn line(self) -> usize {
        self.node.start_position().row + self.line_offset + 1
    }

    pub fn end_line(self) -> usize {
        let mut node = self.node;
        while let Some(last) = self.child(node).children().last() {
            if last.node.end_byte() != node.end_byte() && node.kind() != "block" {
                break;
            }
            node = last.node;
        }
        node.end_position().row + self.line_offset + 1
    }

    pub fn children(self) -> impl Iterator<Item = Self> {
        (0..self.node.named_child_count())
            .filter_map(move |index| self.node.named_child(index as u32))
            .filter(|node| !node.is_extra())
            .map(move |node| self.child(node))
    }

    pub fn tokens(self) -> impl Iterator<Item = Self> {
        (0..self.node.child_count())
            .filter_map(move |index| self.node.child(index as u32))
            .filter(|node| !node.is_extra())
            .map(move |node| self.child(node))
    }

    pub fn field(self, name: &str) -> Option<Self> {
        self.node
            .child_by_field_name(name)
            .map(|node| self.child(node))
    }

    pub fn fields(self, name: &'static str) -> impl Iterator<Item = Self> {
        (0..self.node.child_count()).filter_map(move |index| {
            let index = index as u32;
            if self.node.field_name_for_child(index) == Some(name) {
                self.node.child(index).map(|node| self.child(node))
            } else {
                None
            }
        })
    }

    pub fn unwrapped(mut self) -> Self {
        while matches!(self.kind(), "type" | "parenthesized_expression")
            && let Some(inner) = self.children().next()
        {
            self = inner;
        }
        self
    }

    pub fn definition(self) -> Option<Self> {
        match self.kind() {
            "function_definition" | "class_definition" => Some(self),
            "decorated_definition" => self.field("definition"),
            _ => None,
        }
    }

    pub fn decorators(self) -> impl Iterator<Item = Self> {
        self.children()
            .filter(|child| child.kind() == "decorator")
            .filter_map(|child| child.children().next())
    }

    pub fn attribute(self) -> Option<(Self, Cow<'a, str>)> {
        if self.kind() != "attribute" {
            return None;
        }
        Some((self.field("object")?, self.field("attribute")?.identifier()))
    }

    pub fn parameters(self) -> impl Iterator<Item = Parameter<'a>> {
        let mut positional = true;
        self.field("parameters")
            .into_iter()
            .flat_map(Expr::children)
            .filter_map(move |item| {
                if item.kind() == "keyword_separator" {
                    positional = false;
                }
                let name = match item.kind() {
                    "identifier" | "list_splat_pattern" | "dictionary_splat_pattern" => item,
                    "typed_parameter" => item.children().next()?,
                    "default_parameter" | "typed_default_parameter" => item.field("name")?,
                    _ => return None,
                };
                let name = if matches!(
                    name.kind(),
                    "list_splat_pattern" | "dictionary_splat_pattern"
                ) {
                    positional = false;
                    name.children().next()?
                } else {
                    name
                };
                Some(Parameter {
                    name: name.identifier(),
                    annotation: item.field("type"),
                    default: item.field("value"),
                    positional,
                })
            })
    }

    pub fn bases(self) -> impl Iterator<Item = Self> {
        self.field("superclasses")
            .into_iter()
            .flat_map(Expr::children)
            .filter(|base| !matches!(base.kind(), "keyword_argument" | "dictionary_splat"))
    }

    pub fn import(self) -> Option<Import<'a>> {
        if !matches!(
            self.kind(),
            "import_statement" | "import_from_statement" | "future_import_statement"
        ) {
            return None;
        }
        let mut names: Vec<_> = self
            .fields("name")
            .filter_map(|item| {
                let (dotted, alias) = if item.kind() == "aliased_import" {
                    (
                        item.field("name")?,
                        item.field("alias").map(Expr::identifier),
                    )
                } else {
                    (item, None)
                };
                Some(ImportName {
                    name: dotted.dotted_name(),
                    alias,
                })
            })
            .collect();
        match self.kind() {
            "import_statement" => Some(Import::Modules(names)),
            "import_from_statement" | "future_import_statement" => {
                let module = self.field("module_name");
                let (module, level) = match module {
                    Some(module) if module.kind() == "relative_import" => {
                        let level = module
                            .children()
                            .find(|n| n.kind() == "import_prefix")
                            .map_or(0, |prefix| {
                                prefix.text().chars().filter(|c| *c == '.').count()
                            });
                        (module.children().find(|n| n.kind() == "dotted_name"), level)
                    }
                    _ => (module, 0),
                };
                let module = if self.kind() == "future_import_statement" {
                    "__future__".to_string()
                } else {
                    module.map_or_else(String::new, Expr::dotted_name)
                };
                if self
                    .children()
                    .any(|child| child.kind() == "wildcard_import")
                {
                    names.push(ImportName {
                        name: "*".to_string(),
                        alias: None,
                    });
                }
                Some(Import::Members {
                    module,
                    level,
                    names,
                })
            }
            _ => None,
        }
    }

    pub fn pattern_alias(self) -> Option<Self> {
        self.field("alias").or_else(|| {
            if self.node.parent()?.kind() == "case_pattern" && self.kind() == "as_pattern" {
                self.children().last().filter(|n| n.kind() == "identifier")
            } else {
                None
            }
        })
    }
}

pub(super) struct Parameter<'a> {
    pub name: Cow<'a, str>,
    pub annotation: Option<Expr<'a>>,
    pub default: Option<Expr<'a>>,
    pub positional: bool,
}

pub(super) struct ImportName<'a> {
    pub name: String,
    pub alias: Option<Cow<'a, str>>,
}

pub(super) enum Import<'a> {
    Modules(Vec<ImportName<'a>>),
    Members {
        module: String,
        level: usize,
        names: Vec<ImportName<'a>>,
    },
}

// The grammar can accept an empty suite without reporting a syntax error.
pub(super) fn suite_error(node: Expr<'_>) -> Option<String> {
    if node.kind() == "block" && node.children().next().is_none() {
        return Some(format!(
            "Expected an indented block at line {}",
            node.line()
        ));
    }
    if matches!(node.kind(), "module" | "block") {
        let mut indent = (node.kind() == "module").then_some(0);
        for child in node.children() {
            let prefix = node.source[..child.node.start_byte()].rsplit('\n').next()?;
            if prefix.chars().all(|ch| matches!(ch, ' ' | '\t' | '\x0c')) {
                let columns = prefix.chars().fold(0, |column, ch| match ch {
                    '\t' => column + 8 - column % 8,
                    '\x0c' => 0,
                    _ => column + 1,
                });
                if *indent.get_or_insert(columns) != columns {
                    return Some(format!("Unexpected indentation at line {}", child.line()));
                }
            }
        }
    }
    node.children().find_map(suite_error)
}

pub(super) fn parse_annotation<R>(
    text: &str,
    line: usize,
    visit: impl FnOnce(Expr<'_>) -> R,
) -> Option<R> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(text, None)?;
    let node = Expr {
        node: tree.root_node(),
        source: text,
        line_offset: line.saturating_sub(1),
    };
    if node.node.has_error() {
        return None;
    }
    let mut statements = node.children();
    let statement = statements.next()?;
    if statement.kind() != "expression_statement" || statements.next().is_some() {
        return None;
    }
    let mut values = statement.children();
    let value = values.next()?;
    if values.next().is_some() || matches!(value.kind(), "assignment" | "augmented_assignment") {
        return None;
    }
    Some(visit(value))
}

pub(super) fn string_value(expr: Expr<'_>) -> Option<String> {
    let expr = expr.unwrapped();
    if expr.kind() == "concatenated_string" {
        let mut value = String::new();
        for part in expr.children() {
            value.push_str(&string_value(part)?);
        }
        return Some(value);
    }
    if expr.kind() != "string" {
        return None;
    }
    let start = expr
        .children()
        .find(|child| child.kind() == "string_start")?;
    let end = expr.children().find(|child| child.kind() == "string_end")?;
    let prefix = start
        .text()
        .trim_end_matches(['\'', '"'])
        .to_ascii_lowercase();
    if prefix.chars().any(|ch| !matches!(ch, 'r' | 'u')) {
        return None;
    }
    let content = expr
        .source
        .get(start.node.end_byte()..end.node.start_byte())?;
    if prefix.contains('r') {
        Some(content.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        decode_escapes(&content.replace("\r\n", "\n").replace('\r', "\n"))
    }
}

fn decode_escapes(text: &str) -> Option<String> {
    let mut chars = text.chars().peekable();
    let mut output = String::new();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            output.push(ch);
            continue;
        }
        let next = chars.next()?;
        match next {
            '\n' => {}
            '\\' | '\'' | '"' => output.push(next),
            'a' => output.push('\x07'),
            'b' => output.push('\x08'),
            'f' => output.push('\x0c'),
            'n' => output.push('\n'),
            'r' => output.push('\r'),
            't' => output.push('\t'),
            'v' => output.push('\x0b'),
            'x' | 'u' | 'U' => {
                let width = match next {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let mut code = 0;
                for _ in 0..width {
                    code = code * 16 + chars.next()?.to_digit(16)?;
                }
                output.push(char::from_u32(code)?);
            }
            '0'..='7' => {
                let mut code = next.to_digit(8)?;
                for _ in 0..2 {
                    let Some(digit) = chars.peek().and_then(|digit| digit.to_digit(8)) else {
                        break;
                    };
                    chars.next();
                    code = code * 8 + digit;
                }
                output.push(char::from_u32(code)?);
            }
            other => {
                output.push('\\');
                output.push(other);
            }
        }
    }
    Some(output)
}

fn python_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    format!("{quote}{}{quote}", escaped_string(value, Some(quote)))
}

fn escaped_string(value: &str, quote: Option<char>) -> String {
    let mut result = String::new();
    for ch in value.chars() {
        match ch {
            ch if Some(ch) == quote => {
                result.push('\\');
                result.push(ch);
            }
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c.is_control() && (c as u32) <= 0xff => {
                result.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if c.is_control() => result.push_str(&format!("\\u{:04x}", c as u32)),
            c => result.push(c),
        }
    }
    result
}

enum StringPart {
    Literal(String),
    Field(String),
}

fn render_fstring(expr: Expr<'_>) -> Option<String> {
    let strings: Vec<_> = if expr.kind() == "concatenated_string" {
        expr.children().collect()
    } else {
        vec![expr]
    };
    let mut parts = Vec::new();
    let mut formatted = false;
    for string in strings {
        let start = string
            .children()
            .find(|child| child.kind() == "string_start")?;
        let prefix = start
            .text()
            .trim_end_matches(['\'', '"'])
            .to_ascii_lowercase();
        if !prefix.contains('f') {
            parts.push(StringPart::Literal(string_value(string)?));
            continue;
        }
        formatted = true;
        for child in string.children() {
            match child.kind() {
                "string_content" => {
                    let text = child.text().replace("{{", "{").replace("}}", "}");
                    let text = if prefix.contains('r') {
                        text
                    } else {
                        decode_escapes(&text)?
                    };
                    parts.push(StringPart::Literal(text));
                }
                "interpolation" => {
                    let spec = child.field("format_specifier");
                    let mut conversion = child.field("type_conversion").map_or("", Expr::text);
                    if child.tokens().any(|token| token.kind() == "=") {
                        let end = child
                            .field("type_conversion")
                            .or(spec)
                            .map_or(child.node.end_byte() - 1, |node| node.node.start_byte());
                        parts.push(StringPart::Literal(
                            child.source[child.node.start_byte() + 1..end].to_string(),
                        ));
                        if conversion.is_empty() && spec.is_none() {
                            conversion = "!r";
                        }
                    }
                    parts.push(StringPart::Field(format_interpolation(child, conversion)?));
                }
                _ => {}
            }
        }
    }
    if !formatted {
        return None;
    }
    let quotes = ["'", "\"", "'''", "\"\"\""];
    let quote = quotes
        .into_iter()
        .find(|quote| {
            parts.iter().all(|part| match part {
                StringPart::Field(text) | StringPart::Literal(text) => !text.contains(quote),
            })
        })
        .or_else(|| {
            quotes.into_iter().find(|quote| {
                parts.iter().all(|part| match part {
                    StringPart::Field(text) => !text.contains(quote),
                    StringPart::Literal(_) => true,
                })
            })
        })?;
    let mut result = format!("f{quote}");
    for part in parts {
        match part {
            StringPart::Field(text) => result.push_str(&text),
            StringPart::Literal(text) => {
                let text = text.replace('{', "{{").replace('}', "}}");
                let escape_quote = (quote.len() == 1 || text.contains(quote))
                    .then(|| quote.chars().next())
                    .flatten();
                result.push_str(&escaped_string(&text, escape_quote));
            }
        }
    }
    result.push_str(quote);
    Some(result)
}

fn format_interpolation(expr: Expr<'_>, conversion: &str) -> Option<String> {
    let value = render(expr.field("expression")?);
    let space = if value.starts_with('{') { " " } else { "" };
    let mut result = format!("{{{space}{value}{conversion}");
    if let Some(spec) = expr.field("format_specifier") {
        let mut start = spec.node.start_byte();
        for field in spec
            .children()
            .filter(|node| node.kind() == "format_expression")
        {
            result.push_str(&spec.source[start..field.node.start_byte()]);
            let conversion = field.field("type_conversion").map_or("", Expr::text);
            result.push_str(&format_interpolation(field, conversion)?);
            start = field.node.end_byte();
        }
        result.push_str(&spec.source[start..spec.node.end_byte()]);
    }
    result.push('}');
    Some(result)
}

pub(super) fn render(expr: Expr<'_>) -> String {
    render_at(expr, 0)
}

pub(super) fn render_items<'a>(nodes: impl IntoIterator<Item = Expr<'a>>) -> String {
    nodes.into_iter().map(render).collect::<Vec<_>>().join(", ")
}

fn operator(expr: Expr<'_>) -> &str {
    expr.field("operator").map_or("", Expr::kind)
}

fn precedence(expr: Expr<'_>) -> u8 {
    match expr.kind() {
        "lambda" => 1,
        "conditional_expression" => 2,
        "boolean_operator" if operator(expr) == "or" => 3,
        "boolean_operator" => 4,
        "not_operator" => 5,
        "comparison_operator" => 6,
        "union_type" => 7,
        "binary_operator" => match operator(expr) {
            "|" => 7,
            "^" => 8,
            "&" => 9,
            "<<" | ">>" => 10,
            "+" | "-" => 11,
            "**" => 14,
            _ => 12,
        },
        "unary_operator" => 13,
        "await" => 15,
        "attribute" | "call" | "subscript" => 16,
        _ => 17,
    }
}

fn render_at(expr: Expr<'_>, min_prec: u8) -> String {
    let expr = expr.unwrapped();
    let prec = precedence(expr);
    let items = || render_items(expr.children());
    let field = |name| expr.field(name).map_or_else(String::new, render);
    let unary = |prefix, min_prec| {
        format!(
            "{prefix}{}",
            expr.children()
                .next()
                .map_or_else(String::new, |arg| render_at(arg, min_prec))
        )
    };
    let result = match expr.kind() {
        "identifier" => expr.identifier().into_owned(),
        "true" | "false" | "none" | "ellipsis" | "positional_separator" | "keyword_separator" => {
            expr.text().to_string()
        }
        "float" => render_float(expr.text()),
        "integer" => render_integer(expr.text()),
        "string" | "concatenated_string" => string_value(expr).map_or_else(
            || render_fstring(expr).unwrap_or_else(|| expr.text().to_string()),
            |text| {
                let prefix = if expr
                    .children()
                    .next()
                    .is_some_and(|node| node.text().starts_with('u'))
                {
                    "u"
                } else {
                    ""
                };
                format!("{prefix}{}", python_repr(&text))
            },
        ),
        "dotted_name" => expr.dotted_name(),
        "attribute" => expr.attribute().map_or_else(String::new, |(base, name)| {
            let space = if base.unwrapped().kind() == "integer" {
                " "
            } else {
                ""
            };
            format!("{}{space}.{name}", render_at(base, prec))
        }),
        "call" => {
            let function = expr
                .field("function")
                .map_or_else(String::new, |func| render_at(func, prec));
            format!("{function}{}", field("arguments"))
        }
        "argument_list" | "parameters" => format!("({})", items()),
        "tuple" | "expression_list" | "pattern_list" => {
            let comma = if expr.children().count() == 1 {
                ","
            } else {
                ""
            };
            format!("({}{comma})", items())
        }
        "list" | "type_parameter" => format!("[{}]", items()),
        "set" | "dictionary" => format!("{{{}}}", items()),
        "pair" => format!("{}: {}", field("key"), field("value")),
        "slice" => expr
            .tokens()
            .map(|node| {
                if node.kind() == ":" {
                    ":".to_string()
                } else {
                    render(node)
                }
            })
            .collect(),
        "subscript" => {
            let base = expr
                .field("value")
                .map_or_else(String::new, |base| render_at(base, prec));
            let subscripts: Vec<_> = expr.fields("subscript").collect();
            let comma = if subscripts.len() == 1
                && expr
                    .tokens()
                    .filter(|token| token.kind() != "]")
                    .last()
                    .is_some_and(|node| node.kind() == ",")
            {
                ","
            } else {
                ""
            };
            format!("{base}[{}{comma}]", render_items(subscripts))
        }
        "generic_type" | "member_type" => {
            expr.children()
                .map(render)
                .collect::<Vec<_>>()
                .join(if expr.kind() == "member_type" {
                    "."
                } else {
                    ""
                })
        }
        "union_type" => expr
            .children()
            .map(|item| render_at(item, prec))
            .collect::<Vec<_>>()
            .join(" | "),
        "constrained_type" => expr.children().map(render).collect::<Vec<_>>().join(": "),
        "binary_operator" | "boolean_operator" => {
            let op = operator(expr);
            let power = op == "**";
            let left = expr
                .field("left")
                .map_or_else(String::new, |arg| render_at(arg, prec + u8::from(power)));
            let right = expr.field("right").map_or_else(String::new, |arg| {
                render_at(arg, if power { prec } else { prec + 1 })
            });
            format!("{left} {op} {right}")
        }
        "comparison_operator" => expr
            .tokens()
            .map(|item| {
                if !item.node.is_named() {
                    item.kind().replace("<>", "!=")
                } else {
                    render_at(item, prec + 1)
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        "unary_operator" => unary(operator(expr), prec),
        "not_operator" => unary("not ", prec),
        "await" => unary("await ", prec),
        "list_splat" | "list_splat_pattern" => unary("*", 7),
        "dictionary_splat" | "dictionary_splat_pattern" => unary("**", 7),
        "splat_type" => unary(
            if expr.text().starts_with("**") {
                "**"
            } else {
                "*"
            },
            7,
        ),
        "keyword_argument" | "default_parameter" => format!("{}={}", field("name"), field("value")),
        "typed_default_parameter" => {
            format!("{}: {}={}", field("name"), field("type"), field("value"))
        }
        "typed_parameter" => format!(
            "{}: {}",
            expr.children().next().map_or_else(String::new, render),
            field("type")
        ),
        "conditional_expression" => {
            let mut children = expr.children().map(|arg| render_at(arg, prec + 1));
            let body = children.next().unwrap_or_default();
            let test = children.next().unwrap_or_default();
            let alternative = expr
                .children()
                .last()
                .map_or_else(String::new, |arg| render_at(arg, prec));
            format!("{body} if {test} else {alternative}")
        }
        "lambda" => {
            let params = expr.field("parameters").map_or_else(String::new, |params| {
                format!(" {}", render_items(params.children()))
            });
            format!("lambda{params}: {}", field("body"))
        }
        "named_expression" => format!("({} := {})", field("name"), field("value")),
        "list_comprehension"
        | "set_comprehension"
        | "dictionary_comprehension"
        | "generator_expression" => {
            let (open, close) = match expr.kind() {
                "list_comprehension" => ("[", "]"),
                "generator_expression" => ("(", ")"),
                _ => ("{", "}"),
            };
            let body = expr.children().map(render).collect::<Vec<_>>().join(" ");
            format!("{open}{body}{close}")
        }
        "for_in_clause" => {
            let prefix = if expr.tokens().any(|token| token.kind() == "async") {
                "async "
            } else {
                ""
            };
            let left = expr.field("left").map_or_else(String::new, |left| {
                if matches!(left.kind(), "pattern_list" | "tuple_pattern") {
                    render_items(left.children())
                } else {
                    render(left)
                }
            });
            format!("{prefix}for {left} in {}", field("right"))
        }
        "if_clause" => unary("if ", 3),
        _ => expr.text().to_string(),
    };
    if min_prec > prec {
        format!("({result})")
    } else {
        result
    }
}

fn render_integer(raw: &str) -> String {
    let raw = raw.replace('_', "").to_ascii_lowercase();
    let (radix, digits) = match raw.get(..2) {
        Some("0b") => (2, &raw[2..]),
        Some("0o") => (8, &raw[2..]),
        Some("0x") => (16, &raw[2..]),
        _ => {
            let digits = raw.trim_start_matches('0');
            return if digits.is_empty() {
                "0".to_string()
            } else {
                digits.to_string()
            };
        }
    };
    u128::from_str_radix(digits, radix).map_or(raw, |value| value.to_string())
}

fn render_float(raw: &str) -> String {
    let raw = raw.replace('_', "").to_ascii_lowercase();
    let (number, suffix) = raw
        .strip_suffix('j')
        .map_or((raw.as_str(), ""), |number| (number, "j"));
    let Ok(value) = number.parse::<f64>() else {
        return raw;
    };
    if !value.is_finite() {
        return format!("1e309{suffix}");
    }
    let formatted = format!("{value:?}");
    if let Some((mantissa, exponent)) = formatted.split_once('e')
        && let Ok(exponent) = exponent.parse::<i32>()
    {
        return format!("{mantissa}e{exponent:+03}{suffix}");
    }
    if suffix.is_empty() {
        formatted
    } else {
        format!(
            "{}{suffix}",
            formatted.strip_suffix(".0").unwrap_or(&formatted)
        )
    }
}
