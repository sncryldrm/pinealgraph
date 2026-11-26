use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

/// Deterministic property map stored on nodes and edges.
pub type PropertyMap = BTreeMap<String, PropertyValue>;

/// Property value supported by nodes, edges, and Cypher expressions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PropertyValue {
    /// Cypher `null` value.
    Null,
    /// Boolean value.
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit floating-point number.
    Float(f64),
    /// UTF-8 string.
    String(String),
    /// Homogeneous or heterogeneous list of property values.
    List(Vec<PropertyValue>),
}

impl PropertyValue {
    /// Returns `true` if this value is `PropertyValue::Null`.
    #[inline]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns the contained boolean, if any.
    #[inline]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns the contained `i64`, if any.
    #[inline]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the contained `f64`, if any.
    #[inline]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns a numeric `f64` representation for `Int` or `Float`.
    #[inline]
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Int(v) => Some(*v as f64),
            Self::Float(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the contained string slice, if any.
    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Returns the contained list slice, if any.
    #[inline]
    pub fn as_list(&self) -> Option<&[PropertyValue]> {
        match self {
            Self::List(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    /// Returns a static Cypher-friendly type name for diagnostics.
    #[inline]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "Null",
            Self::Bool(_) => "Boolean",
            Self::Int(_) => "Integer",
            Self::Float(_) => "Float",
            Self::String(_) => "String",
            Self::List(_) => "List",
        }
    }

    /// Cypher three-valued equality semantics.
    ///
    /// Returns `None` if either operand is `Null` (or if comparing lists with indeterminate
    /// `Null` elements at matching positions), otherwise `Some(bool)`.
    pub fn eq_cypher(&self, other: &Self) -> Option<bool> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => None,
            (Self::Bool(a), Self::Bool(b)) => Some(a == b),
            (Self::Int(a), Self::Int(b)) => Some(a == b),
            (Self::Float(a), Self::Float(b)) => Some(a == b),
            (Self::Int(a), Self::Float(b)) => Some((*a as f64) == *b),
            (Self::Float(a), Self::Int(b)) => Some(*a == (*b as f64)),
            (Self::String(a), Self::String(b)) => Some(a == b),
            (Self::List(a), Self::List(b)) => {
                if a.len() != b.len() {
                    return Some(false);
                }
                let mut saw_null = false;
                for (lhs, rhs) in a.iter().zip(b.iter()) {
                    match lhs.eq_cypher(rhs) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => saw_null = true,
                    }
                }
                if saw_null {
                    None
                } else {
                    Some(true)
                }
            }
            _ => Some(false),
        }
    }

    /// Cypher ordering comparison used by `<`, `<=`, `>`, `>=`.
    ///
    /// Returns `None` if either value is `Null`, `NaN`, or of incomparable types.
    pub fn partial_cmp_cypher(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(b)),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b),
            (Self::Int(a), Self::Float(b)) => (*a as f64).partial_cmp(b),
            (Self::Float(a), Self::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Self::String(a), Self::String(b)) => Some(a.cmp(b)),
            (Self::Bool(a), Self::Bool(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    /// Deterministic total ordering used by `ORDER BY` clauses.
    ///
    /// Type precedence follows Cypher conventions: `List < String < Bool < Number < Null`.
    pub fn cmp_order_by(&self, other: &Self) -> Ordering {
        let rank = |v: &Self| -> u8 {
            match v {
                Self::List(_) => 0,
                Self::String(_) => 1,
                Self::Bool(_) => 2,
                Self::Int(_) | Self::Float(_) => 3,
                Self::Null => 4,
            }
        };

        let r_self = rank(self);
        let r_other = rank(other);
        if r_self != r_other {
            return r_self.cmp(&r_other);
        }

        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.total_cmp(b),
            (Self::Int(a), Self::Float(b)) => (*a as f64).total_cmp(b),
            (Self::Float(a), Self::Int(b)) => a.total_cmp(&(*b as f64)),
            (Self::String(a), Self::String(b)) => a.cmp(b),
            (Self::List(a), Self::List(b)) => {
                for (lhs, rhs) in a.iter().zip(b.iter()) {
                    let ord = lhs.cmp_order_by(rhs);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.len().cmp(&b.len())
            }
            _ => Ordering::Equal,
        }
    }
}

impl From<bool> for PropertyValue {
    #[inline]
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for PropertyValue {
    #[inline]
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for PropertyValue {
    #[inline]
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<f64> for PropertyValue {
    #[inline]
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<String> for PropertyValue {
    #[inline]
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for PropertyValue {
    #[inline]
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<Vec<PropertyValue>> for PropertyValue {
    #[inline]
    fn from(value: Vec<PropertyValue>) -> Self {
        Self::List(value)
    }
}

impl fmt::Display for PropertyValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "null"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(i) => write!(f, "{i}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::String(s) => write!(f, "\"{}\"", s.escape_default()),
            Self::List(items) => {
                write!(f, "[")?;
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cypher_equality_and_ordering() {
        assert_eq!(
            PropertyValue::Int(42).eq_cypher(&PropertyValue::Float(42.0)),
            Some(true)
        );
        assert_eq!(PropertyValue::Null.eq_cypher(&PropertyValue::Int(1)), None);
        assert_eq!(
            PropertyValue::Int(5).partial_cmp_cypher(&PropertyValue::Float(5.5)),
            Some(Ordering::Less)
        );
        assert_eq!(
            PropertyValue::String("a".to_owned()).partial_cmp_cypher(&PropertyValue::Int(1)),
            None
        );
        assert_eq!(
            PropertyValue::Int(1).cmp_order_by(&PropertyValue::Null),
            Ordering::Less
        );
    }
}
