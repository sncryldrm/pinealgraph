//! PackStream v1 binary encoder/decoder and GraphEngine/EvalValue conversions for Bolt v4.4–v5.4.

use graph_core::{Edge, GraphError, GraphStore, Node, PropertyMap, PropertyValue, Result};
use graph_engine::{EvalValue, QueryParams};
use std::collections::{BTreeMap, HashMap};

const MAX_PACK_DEPTH: usize = 64;
const MAX_COLLECTION_ALLOC: usize = 4 * 1024 * 1024;

/// PackStream v1 runtime value used by Neo4j Bolt messages and records.
#[derive(Debug, Clone, PartialEq)]
pub enum PackValue {
    /// PackStream `null` (`0xC0`).
    Null,
    /// PackStream boolean (`0xC2` / `0xC3`).
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// IEEE-754 64-bit float (`0xC1`).
    Float(f64),
    /// Byte array (`0xCC` / `0xCD` / `0xCE`).
    Bytes(Vec<u8>),
    /// UTF-8 string (`0x80..=0x8F`, `0xD0..=0xD2`).
    String(String),
    /// Ordered list (`0x90..=0x9F`, `0xD4..=0xD6`).
    List(Vec<PackValue>),
    /// Ordered dictionary (`0xA0..=0xAF`, `0xD8..=0xDA`).
    Map(BTreeMap<String, PackValue>),
    /// Typed Bolt structure (`0xB0..=0xBF`, `0xDC`, `0xDD`).
    Struct {
        /// Structure signature tag byte.
        tag: u8,
        /// Positional structure fields.
        fields: Vec<PackValue>,
    },
}

impl PackValue {
    /// Returns the string slice if this value is `PackValue::String`.
    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Returns the integer if this value is `PackValue::Int`.
    #[inline]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    /// Returns the dictionary if this value is `PackValue::Map`.
    #[inline]
    pub const fn as_map(&self) -> Option<&BTreeMap<String, PackValue>> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }
}

/// Encodes `val` in PackStream v1 wire format into `out`.
pub fn encode_pack_value(val: &PackValue, out: &mut Vec<u8>) -> Result<()> {
    encode_inner(val, out, 0)
}

fn encode_inner(val: &PackValue, out: &mut Vec<u8>, depth: usize) -> Result<()> {
    if depth > MAX_PACK_DEPTH {
        return Err(GraphError::Serialization(
            "PackStream encoding exceeded maximum nesting depth".to_owned(),
        ));
    }
    match val {
        PackValue::Null => out.push(0xC0),
        PackValue::Bool(false) => out.push(0xC2),
        PackValue::Bool(true) => out.push(0xC3),
        PackValue::Int(i) => encode_i64(*i, out),
        PackValue::Float(f) => {
            out.push(0xC1);
            out.extend_from_slice(&f.to_be_bytes());
        }
        PackValue::Bytes(bytes) => {
            let len = bytes.len();
            if len <= u8::MAX as usize {
                out.push(0xCC);
                out.push(len as u8);
            } else if len <= u16::MAX as usize {
                out.push(0xCD);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else if len <= u32::MAX as usize {
                out.push(0xCE);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            } else {
                return Err(GraphError::Serialization(
                    "PackStream bytes length exceeds u32".to_owned(),
                ));
            }
            out.extend_from_slice(bytes);
        }
        PackValue::String(s) => encode_str_bytes(s.as_bytes(), out)?,
        PackValue::List(items) => {
            let len = items.len();
            if len <= 15 {
                out.push(0x90 | (len as u8));
            } else if len <= u8::MAX as usize {
                out.push(0xD4);
                out.push(len as u8);
            } else if len <= u16::MAX as usize {
                out.push(0xD5);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else if len <= u32::MAX as usize {
                out.push(0xD6);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            } else {
                return Err(GraphError::Serialization(
                    "PackStream list length exceeds u32".to_owned(),
                ));
            }
            for item in items {
                encode_inner(item, out, depth + 1)?;
            }
        }
        PackValue::Map(map) => {
            let len = map.len();
            if len <= 15 {
                out.push(0xA0 | (len as u8));
            } else if len <= u8::MAX as usize {
                out.push(0xD8);
                out.push(len as u8);
            } else if len <= u16::MAX as usize {
                out.push(0xD9);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else if len <= u32::MAX as usize {
                out.push(0xDA);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            } else {
                return Err(GraphError::Serialization(
                    "PackStream map length exceeds u32".to_owned(),
                ));
            }
            for (k, v) in map {
                encode_str_bytes(k.as_bytes(), out)?;
                encode_inner(v, out, depth + 1)?;
            }
        }
        PackValue::Struct { tag, fields } => {
            let len = fields.len();
            if len <= 15 {
                out.push(0xB0 | (len as u8));
            } else if len <= u8::MAX as usize {
                out.push(0xDC);
                out.push(len as u8);
            } else if len <= u16::MAX as usize {
                out.push(0xDD);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                return Err(GraphError::Serialization(
                    "PackStream struct fields exceed u16 maximum".to_owned(),
                ));
            }
            out.push(*tag);
            for field in fields {
                encode_inner(field, out, depth + 1)?;
            }
        }
    }
    Ok(())
}

#[inline]
fn encode_i64(i: i64, out: &mut Vec<u8>) {
    if (-16..=127).contains(&i) {
        out.push((i as i8) as u8);
    } else if (i64::from(i8::MIN)..=-17).contains(&i) {
        out.push(0xC8);
        out.push((i as i8) as u8);
    } else if (i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&i) {
        out.push(0xC9);
        out.extend_from_slice(&(i as i16).to_be_bytes());
    } else if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&i) {
        out.push(0xCA);
        out.extend_from_slice(&(i as i32).to_be_bytes());
    } else {
        out.push(0xCB);
        out.extend_from_slice(&i.to_be_bytes());
    }
}

fn encode_str_bytes(bytes: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let len = bytes.len();
    if len <= 15 {
        out.push(0x80 | (len as u8));
    } else if len <= u8::MAX as usize {
        out.push(0xD0);
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(0xD1);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if len <= u32::MAX as usize {
        out.push(0xD2);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    } else {
        return Err(GraphError::Serialization(
            "PackStream string length exceeds u32".to_owned(),
        ));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

/// Decodes a complete single PackStream v1 value from `bytes`.
pub fn decode_pack_value(bytes: &[u8]) -> Result<PackValue> {
    let mut cursor = PackCursor { bytes, pos: 0 };
    let val = decode_inner(&mut cursor, 0)?;
    if cursor.pos != bytes.len() {
        return Err(GraphError::Serialization(format!(
            "trailing {} byte(s) after PackStream message",
            bytes.len() - cursor.pos
        )));
    }
    Ok(val)
}

struct PackCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PackCursor<'a> {
    fn read_u8(&mut self) -> Result<u8> {
        let b =
            self.bytes.get(self.pos).copied().ok_or_else(|| {
                GraphError::Serialization("unexpected EOF in PackStream".to_owned())
            })?;
        self.pos += 1;
        Ok(b)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| GraphError::Serialization("PackStream length overflow".to_owned()))?;
        if end > self.bytes.len() {
            return Err(GraphError::Serialization(
                "truncated PackStream payload".to_owned(),
            ));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u16(&mut self) -> Result<u16> {
        let s = self.read_slice(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let s = self.read_slice(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_i16(&mut self) -> Result<i16> {
        let s = self.read_slice(2)?;
        Ok(i16::from_be_bytes([s[0], s[1]]))
    }

    fn read_i32(&mut self) -> Result<i32> {
        let s = self.read_slice(4)?;
        Ok(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_i64(&mut self) -> Result<i64> {
        let s = self.read_slice(8)?;
        Ok(i64::from_be_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    fn read_f64(&mut self) -> Result<f64> {
        let s = self.read_slice(8)?;
        Ok(f64::from_be_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
}

fn decode_str_body(c: &mut PackCursor<'_>, len: usize) -> Result<String> {
    let slice = c.read_slice(len)?;
    std::str::from_utf8(slice)
        .map(str::to_owned)
        .map_err(|err| GraphError::Serialization(format!("invalid UTF-8 in PackStream: {err}")))
}

fn decode_inner(c: &mut PackCursor<'_>, depth: usize) -> Result<PackValue> {
    if depth > MAX_PACK_DEPTH {
        return Err(GraphError::Serialization(
            "PackStream decoding exceeded maximum nesting depth".to_owned(),
        ));
    }
    let marker = c.read_u8()?;
    // TinyInt: -16..=127 (`0xF0..=0xFF` and `0x00..=0x7F`)
    if (marker as i8) >= -16 {
        return Ok(PackValue::Int(i64::from(marker as i8)));
    }
    match marker {
        0x80..=0x8F => Ok(PackValue::String(decode_str_body(
            c,
            usize::from(marker & 0x0F),
        )?)),
        0x90..=0x9F => decode_list_body(c, usize::from(marker & 0x0F), depth),
        0xA0..=0xAF => decode_map_body(c, usize::from(marker & 0x0F), depth),
        0xB0..=0xBF => decode_struct_body(c, usize::from(marker & 0x0F), depth),
        0xC0 => Ok(PackValue::Null),
        0xC1 => Ok(PackValue::Float(c.read_f64()?)),
        0xC2 => Ok(PackValue::Bool(false)),
        0xC3 => Ok(PackValue::Bool(true)),
        0xC8 => Ok(PackValue::Int(i64::from(c.read_u8()? as i8))),
        0xC9 => Ok(PackValue::Int(i64::from(c.read_i16()?))),
        0xCA => Ok(PackValue::Int(i64::from(c.read_i32()?))),
        0xCB => Ok(PackValue::Int(c.read_i64()?)),
        0xCC => {
            let len = usize::from(c.read_u8()?);
            Ok(PackValue::Bytes(c.read_slice(len)?.to_vec()))
        }
        0xCD => {
            let len = usize::from(c.read_u16()?);
            Ok(PackValue::Bytes(c.read_slice(len)?.to_vec()))
        }
        0xCE => {
            let len = c.read_u32()? as usize;
            if len > MAX_COLLECTION_ALLOC {
                return Err(GraphError::Serialization(
                    "PackStream bytes payload exceeds limit".to_owned(),
                ));
            }
            Ok(PackValue::Bytes(c.read_slice(len)?.to_vec()))
        }
        0xD0 => {
            let len = usize::from(c.read_u8()?);
            Ok(PackValue::String(decode_str_body(c, len)?))
        }
        0xD1 => {
            let len = usize::from(c.read_u16()?);
            Ok(PackValue::String(decode_str_body(c, len)?))
        }
        0xD2 => {
            let len = c.read_u32()? as usize;
            if len > MAX_COLLECTION_ALLOC {
                return Err(GraphError::Serialization(
                    "PackStream string payload exceeds limit".to_owned(),
                ));
            }
            Ok(PackValue::String(decode_str_body(c, len)?))
        }
        0xD4 => {
            let len = usize::from(c.read_u8()?);
            decode_list_body(c, len, depth)
        }
        0xD5 => {
            let len = usize::from(c.read_u16()?);
            decode_list_body(c, len, depth)
        }
        0xD6 => {
            let len = c.read_u32()? as usize;
            decode_list_body(c, len, depth)
        }
        0xD8 => {
            let len = usize::from(c.read_u8()?);
            decode_map_body(c, len, depth)
        }
        0xD9 => {
            let len = usize::from(c.read_u16()?);
            decode_map_body(c, len, depth)
        }
        0xDA => {
            let len = c.read_u32()? as usize;
            decode_map_body(c, len, depth)
        }
        0xDC => {
            let len = usize::from(c.read_u8()?);
            decode_struct_body(c, len, depth)
        }
        0xDD => {
            let len = usize::from(c.read_u16()?);
            decode_struct_body(c, len, depth)
        }
        other => Err(GraphError::Serialization(format!(
            "unsupported PackStream marker 0x{other:02X}"
        ))),
    }
}

fn decode_list_body(c: &mut PackCursor<'_>, len: usize, depth: usize) -> Result<PackValue> {
    if len > MAX_COLLECTION_ALLOC || len > c.bytes.len().saturating_sub(c.pos) {
        return Err(GraphError::Serialization(
            "invalid PackStream list length".to_owned(),
        ));
    }
    let mut items = Vec::with_capacity(len);
    for _ in 0..len {
        items.push(decode_inner(c, depth + 1)?);
    }
    Ok(PackValue::List(items))
}

fn decode_map_key(c: &mut PackCursor<'_>) -> Result<String> {
    let marker = c.read_u8()?;
    match marker {
        0x80..=0x8F => decode_str_body(c, usize::from(marker & 0x0F)),
        0xD0 => {
            let len = usize::from(c.read_u8()?);
            decode_str_body(c, len)
        }
        0xD1 => {
            let len = usize::from(c.read_u16()?);
            decode_str_body(c, len)
        }
        0xD2 => {
            let len = c.read_u32()? as usize;
            if len > MAX_COLLECTION_ALLOC {
                return Err(GraphError::Serialization(
                    "PackStream map key exceeds limit".to_owned(),
                ));
            }
            decode_str_body(c, len)
        }
        other => Err(GraphError::Serialization(format!(
            "expected PackStream string key in map, got marker 0x{other:02X}"
        ))),
    }
}

fn decode_map_body(c: &mut PackCursor<'_>, len: usize, depth: usize) -> Result<PackValue> {
    if len > MAX_COLLECTION_ALLOC || len > c.bytes.len().saturating_sub(c.pos) {
        return Err(GraphError::Serialization(
            "invalid PackStream map length".to_owned(),
        ));
    }
    let mut map = BTreeMap::new();
    for _ in 0..len {
        let key = decode_map_key(c)?;
        let val = decode_inner(c, depth + 1)?;
        map.insert(key, val);
    }
    Ok(PackValue::Map(map))
}

fn decode_struct_body(c: &mut PackCursor<'_>, len: usize, depth: usize) -> Result<PackValue> {
    let tag = c.read_u8()?;
    if len > MAX_COLLECTION_ALLOC || len > c.bytes.len().saturating_sub(c.pos) {
        return Err(GraphError::Serialization(
            "invalid PackStream struct field count".to_owned(),
        ));
    }
    let mut fields = Vec::with_capacity(len);
    for _ in 0..len {
        fields.push(decode_inner(c, depth + 1)?);
    }
    Ok(PackValue::Struct { tag, fields })
}

/// Converts a decoded Bolt parameter dictionary into engine [`QueryParams`].
pub fn pack_map_to_query_params(map: &BTreeMap<String, PackValue>) -> Result<QueryParams> {
    let mut qp = QueryParams::new();
    for (k, v) in map {
        qp.insert(k.clone(), pack_to_eval(v)?);
    }
    Ok(qp)
}

/// Converts a PackStream value (including nested maps/lists and Bolt temporal structs) into [`EvalValue`].
pub fn pack_to_eval(val: &PackValue) -> Result<EvalValue> {
    match val {
        PackValue::Null => Ok(EvalValue::null()),
        PackValue::Bool(b) => Ok(EvalValue::from(*b)),
        PackValue::Int(i) => Ok(EvalValue::from(*i)),
        PackValue::Float(f) => Ok(EvalValue::from(*f)),
        PackValue::String(s) => Ok(EvalValue::from(s.as_str())),
        PackValue::Bytes(bytes) => {
            let items: Vec<PropertyValue> = bytes
                .iter()
                .map(|b| PropertyValue::Int(i64::from(*b)))
                .collect();
            Ok(EvalValue::Scalar(PropertyValue::List(items)))
        }
        PackValue::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(pack_to_eval(item)?);
            }
            Ok(EvalValue::from_list(out))
        }
        PackValue::Map(map) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                out.insert(k.clone(), pack_to_eval(v)?);
            }
            Ok(EvalValue::Map(out))
        }
        PackValue::Struct { tag, fields } => match (*tag, fields.as_slice()) {
            // Neo4j Date ('D' = days since Unix epoch) -> epoch days integer or string
            (b'D', [PackValue::Int(days)]) => Ok(EvalValue::from(*days)),
            // LocalDateTime ('d'), DateTime ('F'/'I') -> seconds/millis scalar fallback
            (b'F' | b'I' | b'd', [PackValue::Int(secs), PackValue::Int(nanos), ..]) => Ok(
                EvalValue::from(secs.saturating_mul(1000) + nanos / 1_000_000),
            ),
            // Legacy DateTimeZoneId ('f') -> epoch seconds
            (b'f', [PackValue::Int(secs), PackValue::Int(_nanos), _tz]) => {
                Ok(EvalValue::from(*secs))
            }
            // LocalTime ('t') / Time ('T') -> nanoseconds
            (b't' | b'T', [PackValue::Int(nanos), ..]) => Ok(EvalValue::from(*nanos)),
            // Duration ('E') -> ISO-like string summary
            (
                b'E',
                [PackValue::Int(mo), PackValue::Int(d), PackValue::Int(s), PackValue::Int(ns)],
            ) => Ok(EvalValue::from(format!("P{mo}M{d}DT{s}S.{ns}NS"))),
            _ => Err(GraphError::InvalidArgument(format!(
                "unsupported PackStream struct parameter tag 0x{tag:02X}"
            ))),
        },
    }
}

fn prop_to_pack(prop: &PropertyValue) -> PackValue {
    match prop {
        PropertyValue::Null => PackValue::Null,
        PropertyValue::Bool(b) => PackValue::Bool(*b),
        PropertyValue::Int(i) => PackValue::Int(*i),
        PropertyValue::Float(f) => PackValue::Float(*f),
        PropertyValue::String(s) => PackValue::String(s.clone()),
        PropertyValue::List(items) => PackValue::List(items.iter().map(prop_to_pack).collect()),
    }
}

fn props_map_to_pack(props: &PropertyMap) -> BTreeMap<String, PackValue> {
    let mut out = BTreeMap::new();
    for (k, v) in props {
        out.insert(k.clone(), prop_to_pack(v));
    }
    out
}

fn node_to_pack(node: &Node, bolt_major: u8) -> PackValue {
    let labels = PackValue::List(node.labels.iter().cloned().map(PackValue::String).collect());
    let props = PackValue::Map(props_map_to_pack(&node.properties));
    let mut fields = vec![PackValue::Int(node.id.as_u64() as i64), labels, props];
    if bolt_major >= 5 {
        fields.push(PackValue::String(format!("4:rgdb:{}", node.id.as_u64())));
    }
    PackValue::Struct { tag: b'N', fields }
}

fn edge_to_pack(edge: &Edge, bolt_major: u8) -> PackValue {
    let props = PackValue::Map(props_map_to_pack(&edge.properties));
    let mut fields = vec![
        PackValue::Int(edge.id.as_u64() as i64),
        PackValue::Int(edge.src.as_u64() as i64),
        PackValue::Int(edge.dst.as_u64() as i64),
        PackValue::String(edge.rel_type.clone()),
        props,
    ];
    if bolt_major >= 5 {
        fields.push(PackValue::String(format!("5:rgdb:{}", edge.id.as_u64())));
        fields.push(PackValue::String(format!("4:rgdb:{}", edge.src.as_u64())));
        fields.push(PackValue::String(format!("4:rgdb:{}", edge.dst.as_u64())));
    }
    PackValue::Struct { tag: b'R', fields }
}

fn unbound_rel_to_pack(edge: &Edge, bolt_major: u8) -> PackValue {
    let props = PackValue::Map(props_map_to_pack(&edge.properties));
    let mut fields = vec![
        PackValue::Int(edge.id.as_u64() as i64),
        PackValue::String(edge.rel_type.clone()),
        props,
    ];
    if bolt_major >= 5 {
        fields.push(PackValue::String(format!("5:rgdb:{}", edge.id.as_u64())));
    }
    PackValue::Struct { tag: b'r', fields }
}

/// Converts a materialized [`EvalValue`] into its Bolt PackStream representation (`v4.4` or `v5.x`).
pub fn eval_to_pack(val: &EvalValue, store: &dyn GraphStore, bolt_major: u8) -> PackValue {
    match val {
        EvalValue::Scalar(p) => prop_to_pack(p),
        EvalValue::Node(node) => node_to_pack(node, bolt_major),
        EvalValue::Edge(edge) => edge_to_pack(edge, bolt_major),
        EvalValue::Map(map) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                out.insert(k.clone(), eval_to_pack(v, store, bolt_major));
            }
            PackValue::Map(out)
        }
        EvalValue::List(items) => PackValue::List(
            items
                .iter()
                .map(|v| eval_to_pack(v, store, bolt_major))
                .collect(),
        ),
        EvalValue::Path { nodes, edges } => {
            let mut node_index = HashMap::<u64, i64>::new();
            let mut unique_nodes = Vec::new();
            let mut ensure_node = |nid: graph_core::NodeId| -> i64 {
                if let Some(&idx) = node_index.get(&nid.as_u64()) {
                    return idx;
                }
                let idx = unique_nodes.len() as i64;
                if let Some(node) = store.get_node(nid) {
                    unique_nodes.push(node_to_pack(node, bolt_major));
                } else {
                    unique_nodes.push(PackValue::Struct {
                        tag: b'N',
                        fields: vec![
                            PackValue::Int(nid.as_u64() as i64),
                            PackValue::List(Vec::new()),
                            PackValue::Map(BTreeMap::new()),
                        ],
                    });
                }
                node_index.insert(nid.as_u64(), idx);
                idx
            };

            if let Some(&start) = nodes.first() {
                let _ = ensure_node(start);
            }

            let mut rel_index = HashMap::<u64, i64>::new();
            let mut unique_rels = Vec::new();
            let mut indices = Vec::with_capacity(edges.len() * 2);

            for (hop_idx, &eid) in edges.iter().enumerate() {
                let Some(prev_nid) = nodes.get(hop_idx).copied() else {
                    break;
                };
                let Some(next_nid) = nodes.get(hop_idx + 1).copied() else {
                    break;
                };
                let node_pos = ensure_node(next_nid);
                let rel_1based = if let Some(&idx) = rel_index.get(&eid.as_u64()) {
                    idx
                } else {
                    let idx = (unique_rels.len() + 1) as i64;
                    if let Some(edge) = store.get_edge(eid) {
                        unique_rels.push(unbound_rel_to_pack(edge, bolt_major));
                    } else {
                        unique_rels.push(PackValue::Struct {
                            tag: b'r',
                            fields: vec![
                                PackValue::Int(eid.as_u64() as i64),
                                PackValue::String("UNKNOWN".to_owned()),
                                PackValue::Map(BTreeMap::new()),
                            ],
                        });
                    }
                    rel_index.insert(eid.as_u64(), idx);
                    idx
                };
                let forward = store
                    .get_edge(eid)
                    .map_or(true, |edge| edge.src == prev_nid);
                indices.push(PackValue::Int(if forward {
                    rel_1based
                } else {
                    -rel_1based
                }));
                indices.push(PackValue::Int(node_pos));
            }

            PackValue::Struct {
                tag: b'P',
                fields: vec![
                    PackValue::List(unique_nodes),
                    PackValue::List(unique_rels),
                    PackValue::List(indices),
                ],
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use graph_core::GraphStore;
    use graph_storage::InMemoryGraphStore;

    fn ok<T, E: std::fmt::Debug>(res: std::result::Result<T, E>) -> T {
        match res {
            Ok(v) => v,
            Err(err) => panic!("unexpected PackStream test error: {err:?}"),
        }
    }

    #[test]
    fn packstream_round_trip_covers_all_types_and_boundaries() {
        let mut big_map = BTreeMap::new();
        for i in 0..20 {
            big_map.insert(format!("k_{i}"), PackValue::Int(i));
        }
        let samples = vec![
            PackValue::Null,
            PackValue::Bool(false),
            PackValue::Bool(true),
            PackValue::Int(-16),
            PackValue::Int(-17),
            PackValue::Int(0),
            PackValue::Int(127),
            PackValue::Int(128),
            PackValue::Int(i16::MIN.into()),
            PackValue::Int(i32::MAX.into()),
            PackValue::Int(i64::MIN),
            PackValue::Int(i64::MAX),
            PackValue::Float(123.625),
            PackValue::Bytes(vec![1, 2, 3, 255]),
            PackValue::Bytes(vec![7; 300]),
            PackValue::String("short".to_owned()),
            PackValue::String("x".repeat(260)),
            PackValue::List((0..20).map(PackValue::Int).collect()),
            PackValue::Map(big_map),
            PackValue::Struct {
                tag: 0x01,
                fields: vec![PackValue::String("agent".to_owned()), PackValue::Bool(true)],
            },
        ];

        for val in &samples {
            let mut buf = Vec::new();
            ok(encode_pack_value(val, &mut buf));
            let decoded = ok(decode_pack_value(&buf));
            assert_eq!(&decoded, val);
        }

        // Truncated / malformed payloads fail cleanly without panicking.
        assert!(decode_pack_value(&[]).is_err());
        assert!(decode_pack_value(&[0xD0, 5, b'a', b'b']).is_err());
        assert!(decode_pack_value(&[0xC0, 0xC0]).is_err());
    }

    #[test]
    fn converts_bolt4_and_bolt5_nodes_edges_and_paths() {
        let mut store = InMemoryGraphStore::new_in_memory();
        let n1 = ok(store.create_node(vec!["Switch".to_owned()], PropertyMap::new()));
        let n2 = ok(store.create_node(vec!["Breaker".to_owned()], PropertyMap::new()));
        let e1 = ok(store.create_edge(n1, n2, "FEEDS".to_owned(), PropertyMap::new()));

        let eval_path = EvalValue::Path {
            nodes: vec![n2, n1],
            edges: vec![e1],
        };
        let pack5 = eval_to_pack(&eval_path, &store, 5);
        let PackValue::Struct { tag: b'P', fields } = pack5 else {
            panic!("expected Path struct");
        };
        assert_eq!(fields.len(), 3);
        // Backwards traversal produces negative 1-based rel index (-1).
        assert_eq!(
            fields[2],
            PackValue::List(vec![PackValue::Int(-1), PackValue::Int(1)])
        );

        let pack4_node = eval_to_pack(
            &EvalValue::Node(ok(store.get_node(n1).cloned().ok_or("missing n1"))),
            &store,
            4,
        );
        let PackValue::Struct {
            tag: b'N',
            fields: f4,
        } = pack4_node
        else {
            panic!("expected Node struct");
        };
        assert_eq!(f4.len(), 3);
    }
}
