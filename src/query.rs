use serde_json::{Value, json};
pub(crate) fn next_offset(offset: usize, shown: usize, total: usize) -> Option<usize> {
    let next = offset.saturating_add(shown);
    (next < total).then_some(next)
}

pub(crate) fn symbol_location(symbol: &Value) -> Value {
    json!({
        "id": symbol["id"], "file": symbol["file"], "name": symbol["name"],
        "qualname": symbol["qualname"], "kind": symbol["kind"],
        "line": symbol["line"], "end_line": symbol["end_line"],
    })
}
