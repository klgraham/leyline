//! File-local syntax facts used by the Python, JavaScript, Rust and Zig resolvers.
//! Children occupy contiguous slots. IDs are unique across simultaneously mapped files.
use bytemuck::{Pod, Zeroable};
use std::io::Write;
use std::ops::Range;
use tree_sitter::{Language, Point};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Record {
    parent: u32,
    first: u32,
    count: u32,
    start: u32,
    end: u32,
    start_row: u32,
    start_col: u32,
    end_row: u32,
    end_col: u32,
    kind: u16,
    field: u16,
    flags: u32,
}

pub(crate) fn encode(root: tree_sitter::Node<'_>) -> anyhow::Result<Vec<u8>> {
    let mut records = vec![Record::zeroed()];
    let mut pending = vec![(root, 0, 0, 0)];
    while let Some((n, id, parent, field)) = pending.pop() {
        let first = u32::try_from(records.len())?;
        let count = u32::try_from(n.child_count())?;
        let end = first
            .checked_add(count)
            .ok_or_else(|| anyhow::anyhow!("too many syntax nodes in one file"))?;
        records.resize(end as usize, Record::zeroed());
        let start = n.start_position();
        let finish = n.end_position();
        records[id as usize] = Record {
            parent,
            first,
            count,
            start: n.start_byte().try_into()?,
            end: n.end_byte().try_into()?,
            start_row: start.row.try_into()?,
            start_col: start.column.try_into()?,
            end_row: finish.row.try_into()?,
            end_col: finish.column.try_into()?,
            kind: n.kind_id(),
            field,
            flags: u32::from(n.is_named()) | (u32::from(n.is_extra()) << 1),
        };
        let mut cursor = n.walk();
        if cursor.goto_first_child() {
            for i in 0..count {
                pending.push((
                    cursor.node(),
                    first + i,
                    id,
                    cursor.field_id().map_or(0, |f| f.get()),
                ));
                cursor.goto_next_sibling();
            }
        }
    }
    let mut frame = lz4_flex::frame::FrameEncoder::new(Vec::new());
    frame.write_all(bytemuck::cast_slice(&records))?;
    Ok(frame.finish()?)
}

#[derive(Clone, Copy)]
pub(crate) enum Node<'a> {
    Live(tree_sitter::Node<'a>),
    Stored {
        records: &'a [Record],
        lang: &'a Language,
        idx: u32,
    },
}
impl PartialEq for Node<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}
impl Eq for Node<'_> {}

impl<'a> Node<'a> {
    pub fn root(bytes: &'a [u8], lang: &'a Language) -> anyhow::Result<Self> {
        let records = bytemuck::try_cast_slice(bytes)
            .map_err(|_| anyhow::anyhow!("invalid syntax records"))?;
        anyhow::ensure!(!records.is_empty(), "empty syntax tree");
        Ok(Self::Stored {
            records,
            lang,
            idx: 0,
        })
    }
    pub fn id(self) -> usize {
        match self {
            Self::Live(n) => n.id(),
            Self::Stored { records, idx, .. } => {
                std::ptr::from_ref(&records[idx as usize]) as usize
            }
        }
    }
    pub fn kind(self) -> &'static str {
        match self {
            Self::Live(n) => n.kind(),
            Self::Stored { records, lang, idx } => lang
                .node_kind_for_id(records[idx as usize].kind)
                .expect("versioned grammar"),
        }
    }
    pub fn parent(self) -> Option<Self> {
        match self {
            Self::Live(n) => n.parent().map(Self::Live),
            Self::Stored { records, lang, idx } if idx != 0 => Some(Self::Stored {
                records,
                lang,
                idx: records[idx as usize].parent,
            }),
            _ => None,
        }
    }
    pub fn child_count(self) -> usize {
        match self {
            Self::Live(n) => n.child_count(),
            Self::Stored { records, idx, .. } => records[idx as usize].count as usize,
        }
    }
    pub fn child(self, i: u32) -> Option<Self> {
        match self {
            Self::Live(n) => n.child(i).map(Self::Live),
            Self::Stored { records, lang, idx } => {
                let r = &records[idx as usize];
                (i < r.count).then(|| Self::Stored {
                    records,
                    lang,
                    idx: r.first + i,
                })
            }
        }
    }
    pub fn children(self) -> impl DoubleEndedIterator<Item = Self> {
        (0..self.child_count() as u32).map(move |i| self.child(i).unwrap())
    }
    pub fn field_name_for_child(self, i: u32) -> Option<&'static str> {
        match self {
            Self::Live(n) => n.field_name_for_child(i),
            Self::Stored { records, lang, idx } => {
                let r = &records[idx as usize];
                if i >= r.count {
                    return None;
                }
                lang.field_name_for_id(records[(r.first + i) as usize].field)
            }
        }
    }
    pub fn child_by_field_name(self, name: &str) -> Option<Self> {
        match self {
            Self::Live(n) => n.child_by_field_name(name).map(Self::Live),
            Self::Stored { .. } => (0..self.child_count() as u32)
                .find(|&i| self.field_name_for_child(i) == Some(name))
                .and_then(|i| self.child(i)),
        }
    }
    pub fn prev_named_sibling(self) -> Option<Self> {
        match self {
            Self::Live(n) => n.prev_named_sibling().map(Self::Live),
            Self::Stored { records, lang, idx } => {
                if idx == 0 {
                    return None;
                }
                let start = records[records[idx as usize].parent as usize].first;
                (start..idx)
                    .rev()
                    .map(|idx| Self::Stored { records, lang, idx })
                    .find(|n| n.is_named())
            }
        }
    }
    pub fn has_error(self) -> bool {
        matches!(self,Self::Live(n) if n.has_error())
    }
    pub fn is_named(self) -> bool {
        match self {
            Self::Live(n) => n.is_named(),
            Self::Stored { records, idx, .. } => records[idx as usize].flags & 1 != 0,
        }
    }
    pub fn is_extra(self) -> bool {
        match self {
            Self::Live(n) => n.is_extra(),
            Self::Stored { records, idx, .. } => records[idx as usize].flags & 2 != 0,
        }
    }
    pub fn start_byte(self) -> usize {
        match self {
            Self::Live(n) => n.start_byte(),
            Self::Stored { records, idx, .. } => records[idx as usize].start as usize,
        }
    }
    pub fn end_byte(self) -> usize {
        match self {
            Self::Live(n) => n.end_byte(),
            Self::Stored { records, idx, .. } => records[idx as usize].end as usize,
        }
    }
    pub fn byte_range(self) -> Range<usize> {
        self.start_byte()..self.end_byte()
    }
    pub fn start_position(self) -> Point {
        match self {
            Self::Live(n) => n.start_position(),
            Self::Stored { records, idx, .. } => {
                let r = &records[idx as usize];
                Point::new(r.start_row as usize, r.start_col as usize)
            }
        }
    }
    pub fn end_position(self) -> Point {
        match self {
            Self::Live(n) => n.end_position(),
            Self::Stored { records, idx, .. } => {
                let r = &records[idx as usize];
                Point::new(r.end_row as usize, r.end_col as usize)
            }
        }
    }
}

pub(crate) struct AnalysisFile<'a> {
    pub root: Option<Node<'a>>,
    pub text: &'a str,
    pub error: Option<&'a str>,
}
