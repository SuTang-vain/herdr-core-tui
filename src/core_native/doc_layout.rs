//! Convert between herdr-core layout documents and the local layout tree.
//!
//! The desktop app stores its layout in a core document:
//!
//! ```json
//! {"spaces": [{"folder": "/repo", "id": "sp1", "name": "main",
//!             "tabs": [{"id": "tb1", "name": "main",
//!                       "root": {"id": "row1", "type": "row",
//!                                "children": [
//!                                  {"id": "p1", "type": "block",
//!                                   "content": {"terminal": "t7"},
//!                                   "size": {"weight": 0.5}},
//!                                  ...]}}]}]}
//! ```
//!
//! `row` places children side by side (our `Horizontal`), `column` stacks them
//! (`Vertical`), and each child carries a relative `size.weight`. The document
//! tree is n-ary while `TileLayout` is binary, so conversion folds children
//! into chained splits, preserving each child's share of the total.

use serde_json::{json, Value};

use crate::persist::{DirectionSnapshot, LayoutSnapshot};

/// A layout tree that keeps the core terminal address of every leaf, which the
/// numeric-only `LayoutSnapshot` cannot carry.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DocNode {
    Pane {
        address: String,
    },
    Split {
        direction: DirectionSnapshot,
        ratio: f32,
        first: Box<DocNode>,
        second: Box<DocNode>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DocSpace {
    pub id: String,
    pub name: Option<String>,
    pub folder: Option<String>,
    pub tabs: Vec<DocTab>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DocTab {
    pub id: String,
    pub name: Option<String>,
    pub root: Option<DocNode>,
}

/// Parse the `herdr-app` document body. Unknown shapes yield no spaces rather
/// than an error, so an unrelated document cannot break the client.
pub(crate) fn parse_spaces(document: &Value) -> Vec<DocSpace> {
    document
        .get("spaces")
        .and_then(Value::as_array)
        .map(|spaces| spaces.iter().filter_map(parse_space).collect())
        .unwrap_or_default()
}

fn parse_space(value: &Value) -> Option<DocSpace> {
    let id = value.get("id").and_then(Value::as_str)?.to_string();
    Some(DocSpace {
        id,
        name: non_empty(value.get("name")),
        folder: value
            .get("folder")
            .and_then(Value::as_str)
            .map(str::to_string),
        tabs: value
            .get("tabs")
            .and_then(Value::as_array)
            .map(|tabs| tabs.iter().filter_map(parse_tab).collect())
            .unwrap_or_default(),
    })
}

fn parse_tab(value: &Value) -> Option<DocTab> {
    let id = value.get("id").and_then(Value::as_str)?.to_string();
    Some(DocTab {
        id,
        name: non_empty(value.get("name")),
        root: value.get("root").and_then(parse_node),
    })
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn parse_node(value: &Value) -> Option<DocNode> {
    match value.get("type").and_then(Value::as_str)? {
        "block" => {
            let address = value
                .get("content")
                .and_then(|content| content.get("terminal"))
                .and_then(Value::as_str)
                .filter(|address| !address.is_empty())?
                .to_string();
            Some(DocNode::Pane { address })
        }
        kind @ ("row" | "column") => {
            let children = value.get("children").and_then(Value::as_array)?;
            let direction = if kind == "row" {
                DirectionSnapshot::Horizontal
            } else {
                DirectionSnapshot::Vertical
            };
            let weights: Vec<f32> = children.iter().map(child_weight).collect();
            fold_children(children, &weights, direction)
        }
        _ => None,
    }
}

fn child_weight(value: &Value) -> f32 {
    value
        .get("size")
        .and_then(|size| size.get("weight"))
        .and_then(Value::as_f64)
        .map(|weight| weight as f32)
        .filter(|weight| weight.is_finite() && *weight > 0.0)
        .unwrap_or(1.0)
        .max(0.01)
}

/// Fold an n-ary split into chained binary splits. The first child keeps its
/// share of the total; the rest become one nested subtree.
fn fold_children(
    children: &[Value],
    weights: &[f32],
    direction: DirectionSnapshot,
) -> Option<DocNode> {
    let (first, rest) = children.split_first()?;
    let first_node = parse_node(first)?;
    if rest.is_empty() {
        return Some(first_node);
    }
    let rest_node = fold_children(rest, &weights[1..], direction)?;
    let total: f32 = weights.iter().sum();
    let ratio = (weights[0] / total).clamp(0.1, 0.9);
    Some(DocNode::Split {
        direction,
        ratio,
        first: Box::new(first_node),
        second: Box::new(rest_node),
    })
}

impl DocNode {
    /// Build the matching `LayoutSnapshot` and the pane id each address lands
    /// on, so the caller can attach real terminals to the tree.
    pub(crate) fn to_layout(&self) -> (LayoutSnapshot, Vec<(String, u32)>) {
        let mut addresses = Vec::new();
        let snapshot = self.build(&mut addresses);
        (snapshot, addresses)
    }

    fn build(&self, addresses: &mut Vec<(String, u32)>) -> LayoutSnapshot {
        match self {
            DocNode::Pane { address } => {
                let pane_id = addresses.len() as u32;
                addresses.push((address.clone(), pane_id));
                LayoutSnapshot::Pane(pane_id)
            }
            DocNode::Split {
                direction,
                ratio,
                first,
                second,
            } => LayoutSnapshot::Split {
                direction: *direction,
                ratio: *ratio,
                first: Box::new(first.build(addresses)),
                second: Box::new(second.build(addresses)),
            },
        }
    }

    /// Every terminal address in this tree, in leaf order.
    pub(crate) fn addresses(&self) -> Vec<String> {
        let mut found = Vec::new();
        self.collect_addresses(&mut found);
        found
    }

    fn collect_addresses(&self, found: &mut Vec<String>) {
        match self {
            DocNode::Pane { address } => found.push(address.clone()),
            DocNode::Split { first, second, .. } => {
                first.collect_addresses(found);
                second.collect_addresses(found);
            }
        }
    }

    /// Serialize back into the app document form.
    pub(crate) fn to_json(&self, id: &str) -> Value {
        match self {
            DocNode::Pane { address } => json!({
                "id": id,
                "type": "block",
                "content": { "terminal": address },
                "size": { "weight": 1.0 },
            }),
            DocNode::Split {
                direction,
                first,
                second,
                ..
            } => json!({
                "id": id,
                "type": match direction {
                    DirectionSnapshot::Horizontal => "row",
                    DirectionSnapshot::Vertical => "column",
                },
                "children": [
                    first.to_json(&format!("{id}-a")),
                    second.to_json(&format!("{id}-b")),
                ],
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> Value {
        json!({
            "spaces": [
                {
                    "folder": "/repo",
                    "id": "sp1",
                    "name": "main",
                    "tabs": [
                        {
                            "id": "tb1",
                            "name": "work",
                            "root": {
                                "id": "row1",
                                "type": "row",
                                "children": [
                                    {"id": "p1", "type": "block",
                                     "content": {"terminal": "t7"},
                                     "size": {"weight": 0.75}},
                                    {"id": "p2", "type": "block",
                                     "content": {"terminal": "t9"},
                                     "size": {"weight": 0.25}},
                                ],
                            },
                        },
                        {"id": "tb2", "name": "", "root": null},
                    ],
                },
                {"id": "sp2", "tabs": []},
            ]
        })
    }

    #[test]
    fn parses_spaces_tabs_and_weighted_splits() {
        let spaces = parse_spaces(&document());
        assert_eq!(spaces.len(), 2);

        let first = &spaces[0];
        assert_eq!(first.id, "sp1");
        assert_eq!(first.name.as_deref(), Some("main"));
        assert_eq!(first.folder.as_deref(), Some("/repo"));
        assert_eq!(first.tabs.len(), 2);
        assert_eq!(first.tabs[0].id, "tb1");
        // An empty name means "unnamed", not a blank label.
        assert_eq!(first.tabs[1].name, None);
        assert!(first.tabs[1].root.is_none());
        assert_eq!(spaces[1].name, None);
        assert!(spaces[1].tabs.is_empty());

        let Some(DocNode::Split {
            direction,
            ratio,
            first,
            second,
        }) = &spaces[0].tabs[0].root
        else {
            panic!("expected a split root");
        };
        assert_eq!(*direction, DirectionSnapshot::Horizontal);
        assert!((ratio - 0.75).abs() < 0.001, "ratio was {ratio}");
        assert_eq!(
            **first,
            DocNode::Pane {
                address: "t7".into()
            }
        );
        assert_eq!(
            **second,
            DocNode::Pane {
                address: "t9".into()
            }
        );
    }

    #[test]
    fn folds_three_children_into_nested_splits_with_shares() {
        let value = json!({
            "spaces": [{
                "id": "sp1",
                "tabs": [{
                    "id": "tb1",
                    "root": {
                        "id": "row1", "type": "row",
                        "children": [
                            {"id": "a", "type": "block", "content": {"terminal": "t1"}, "size": {"weight": 2.0}},
                            {"id": "b", "type": "block", "content": {"terminal": "t2"}, "size": {"weight": 1.0}},
                            {"id": "c", "type": "block", "content": {"terminal": "t3"}, "size": {"weight": 1.0}},
                        ],
                    },
                }],
            }],
        });
        let spaces = parse_spaces(&value);
        let Some(DocNode::Split {
            ratio,
            first,
            second,
            ..
        }) = &spaces[0].tabs[0].root
        else {
            panic!("expected a split root");
        };
        assert!((ratio - 0.5).abs() < 0.001, "outer ratio was {ratio}");
        assert_eq!(
            **first,
            DocNode::Pane {
                address: "t1".into()
            }
        );
        let DocNode::Split { ratio, .. } = &**second else {
            panic!("expected the remaining children to nest");
        };
        assert!((ratio - 0.5).abs() < 0.001, "inner ratio was {ratio}");
    }

    #[test]
    fn columns_map_to_vertical_splits() {
        let value = json!({
            "spaces": [{"id": "sp1", "tabs": [{"id": "tb1", "root": {
                "id": "c1", "type": "column",
                "children": [
                    {"id": "a", "type": "block", "content": {"terminal": "t1"}, "size": {"weight": 1.0}},
                    {"id": "b", "type": "block", "content": {"terminal": "t2"}, "size": {"weight": 1.0}},
                ],
            }}]}],
        });
        let spaces = parse_spaces(&value);
        let Some(DocNode::Split { direction, .. }) = &spaces[0].tabs[0].root else {
            panic!("expected a split root");
        };
        assert_eq!(*direction, DirectionSnapshot::Vertical);
    }

    #[test]
    fn unknown_or_empty_documents_yield_no_spaces() {
        for document in [
            json!({}),
            json!({"spaces": []}),
            json!({"spaces": "nope"}),
            json!({"spaces": [{"name": "no id"}]}),
        ] {
            assert!(
                parse_spaces(&document).is_empty(),
                "expected none for {document}"
            );
        }
    }

    #[test]
    fn a_space_survives_an_unreadable_tab() {
        // A space is only as invalid as its own fields: an unknown node type or
        // a missing tab id drops that tab, never the whole space.
        let spaces = parse_spaces(&json!(
            {"spaces": [{
                "id": "sp1",
                "tabs": [
                    {"root": {"type": "mystery"}},
                    {"id": "t", "root": {"type": "block", "content": {"terminal": "t9"}}},
                ],
            }]}
        ));
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0].tabs.len(), 1);
        assert_eq!(spaces[0].tabs[0].id, "t");
        assert_eq!(
            spaces[0].tabs[0].root,
            Some(DocNode::Pane {
                address: "t9".into()
            })
        );
    }

    #[test]
    fn to_layout_keeps_addresses_in_leaf_order() {
        let node = DocNode::Split {
            direction: DirectionSnapshot::Horizontal,
            ratio: 0.5,
            first: Box::new(DocNode::Pane {
                address: "t7".into(),
            }),
            second: Box::new(DocNode::Split {
                direction: DirectionSnapshot::Vertical,
                ratio: 0.25,
                first: Box::new(DocNode::Pane {
                    address: "t9".into(),
                }),
                second: Box::new(DocNode::Pane {
                    address: "t10".into(),
                }),
            }),
        };
        let (snapshot, addresses) = node.to_layout();
        assert_eq!(
            addresses,
            vec![
                ("t7".to_string(), 0),
                ("t9".to_string(), 1),
                ("t10".to_string(), 2)
            ]
        );
        assert_eq!(
            snapshot,
            LayoutSnapshot::Split {
                direction: DirectionSnapshot::Horizontal,
                ratio: 0.5,
                first: Box::new(LayoutSnapshot::Pane(0)),
                second: Box::new(LayoutSnapshot::Split {
                    direction: DirectionSnapshot::Vertical,
                    ratio: 0.25,
                    first: Box::new(LayoutSnapshot::Pane(1)),
                    second: Box::new(LayoutSnapshot::Pane(2)),
                }),
            }
        );
    }

    #[test]
    fn round_trips_a_tree_through_the_document_form() {
        let node = DocNode::Split {
            direction: DirectionSnapshot::Horizontal,
            ratio: 0.5,
            first: Box::new(DocNode::Pane {
                address: "t11".into(),
            }),
            second: Box::new(DocNode::Pane {
                address: "t12".into(),
            }),
        };
        let json = node.to_json("root");
        assert_eq!(json["type"], "row");
        assert_eq!(json["children"][0]["content"]["terminal"], "t11");
        assert_eq!(json["children"][1]["content"]["terminal"], "t12");

        let reparsed = parse_node(&json).expect("reparse");
        assert_eq!(reparsed, node);
    }

    #[test]
    fn a_single_child_split_collapses_to_that_child() {
        let value = json!({
            "spaces": [{"id": "sp1", "tabs": [{"id": "t", "root": {
                "id": "row1", "type": "row",
                "children": [
                    {"id": "a", "type": "block", "content": {"terminal": "t5"}, "size": {"weight": 1.0}},
                ],
            }}]}],
        });
        let spaces = parse_spaces(&value);
        assert_eq!(
            spaces[0].tabs[0].root,
            Some(DocNode::Pane {
                address: "t5".into()
            })
        );
    }
}
