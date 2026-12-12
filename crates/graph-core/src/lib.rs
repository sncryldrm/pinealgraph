//! Core data model, error types, and `GraphStore` trait for the embedded property graph database.

pub mod entity;
pub mod error;
pub mod id;
pub mod store;
pub mod value;

pub use entity::{Edge, Node};
pub use error::{GraphError, Result};
pub use id::{AdjEntry, Direction, EdgeId, NodeId};
pub use store::{CompactionStats, GraphStore};
pub use value::{PropertyMap, PropertyValue};

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn ids_and_directions_work() {
        let n0 = NodeId::new(0);
        let n1 = NodeId::from(1_u64);
        assert_eq!(n0.as_u64(), 0);
        assert_eq!(u64::from(n1), 1);
        assert_eq!(format!("{n0}"), "NodeId(0)");

        let e0 = EdgeId::new(7);
        assert_eq!(u64::from(e0), 7);
        assert_eq!(format!("{e0}"), "EdgeId(7)");

        assert_eq!(Direction::Outgoing.reverse(), Direction::Incoming);
        assert_eq!(Direction::Incoming.reverse(), Direction::Outgoing);
        assert_eq!(Direction::Both.reverse(), Direction::Both);

        let adj = AdjEntry::new(e0, n1, Direction::Outgoing);
        assert_eq!(adj.edge_id, e0);
        assert_eq!(adj.neighbor_id, n1);
    }

    #[test]
    fn node_deduplicates_labels_and_reads_properties() {
        let mut props = PropertyMap::new();
        props.insert("name".to_owned(), PropertyValue::from("Alice"));
        props.insert("age".to_owned(), PropertyValue::from(30_i64));

        let node = Node::new(
            NodeId::new(1),
            vec!["Person".to_owned(), "Admin".to_owned(), "Person".to_owned()],
            props,
        );
        assert_eq!(node.labels, vec!["Person", "Admin"]);
        assert!(node.has_label("Person"));
        assert!(!node.has_label("Ghost"));
        assert_eq!(
            node.property("name"),
            Some(&PropertyValue::String("Alice".to_owned()))
        );
    }

    #[test]
    fn edge_other_node_handles_both_ends_and_self_loop() {
        let a = NodeId::new(1);
        let b = NodeId::new(2);
        let c = NodeId::new(3);
        let edge = Edge::new(
            EdgeId::new(10),
            a,
            b,
            "KNOWS".to_owned(),
            PropertyMap::new(),
        );
        assert_eq!(edge.other_node(a), Some(b));
        assert_eq!(edge.other_node(b), Some(a));
        assert_eq!(edge.other_node(c), None);

        let self_loop = Edge::new(EdgeId::new(11), a, a, "SELF".to_owned(), PropertyMap::new());
        assert_eq!(self_loop.other_node(a), Some(a));
    }

    #[test]
    fn property_value_semantics_and_display() {
        assert!(PropertyValue::Null.is_null());
        assert_eq!(PropertyValue::from(true).as_bool(), Some(true));
        assert_eq!(PropertyValue::from(10_i32).as_i64(), Some(10));
        assert_eq!(PropertyValue::from(2.5_f64).as_f64(), Some(2.5));
        assert_eq!(PropertyValue::from(10_i64).as_number(), Some(10.0));
        assert_eq!(PropertyValue::from("hi").as_str(), Some("hi"));

        let list = PropertyValue::from(vec![PropertyValue::Int(1), PropertyValue::Null]);
        assert_eq!(list.type_name(), "List");
        assert_eq!(format!("{list}"), "[1, null]");
        assert_eq!(
            list.eq_cypher(&PropertyValue::List(vec![
                PropertyValue::Int(1),
                PropertyValue::Int(2)
            ])),
            None
        );
        assert_eq!(
            list.eq_cypher(&PropertyValue::List(vec![
                PropertyValue::Int(9),
                PropertyValue::Null
            ])),
            Some(false)
        );
        assert_eq!(
            PropertyValue::String("a".to_owned()).cmp_order_by(&PropertyValue::Bool(false)),
            Ordering::Less
        );
    }

    #[test]
    fn graph_error_display_messages_are_clear() {
        let err = GraphError::NodeHasIncidentEdges(NodeId::new(42));
        assert!(err.to_string().contains("NodeId(42)"));
        assert!(err.to_string().contains("DETACH DELETE"));

        let parse_err = GraphError::Parse {
            line: 2,
            column: 9,
            message: "unexpected token".to_owned(),
        };
        assert_eq!(
            parse_err.to_string(),
            "parse error at line 2, column 9: unexpected token"
        );
    }
}
