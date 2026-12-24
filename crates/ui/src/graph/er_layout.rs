//! Deterministic, pure auto-layout for DataGrip-style entity-relationship diagrams.
//!
//! The layout is independent of GPUI so it can be unit-tested directly. Tables are split into
//! connected components over the undirected foreign-key graph (ignoring self-loops for component
//! membership), each component is layered by BFS from its highest-degree table and refined with
//! barycenter sweeps, components are shelf-packed, and isolated tables form a neat grid below.

use std::collections::{HashMap, HashSet, VecDeque};

use kestrel_core::{DiagramSchema, TableId};

/// Width of one table card in world units.
pub const ER_CARD_W: f32 = 240.0;
/// Height of a table card header in world units.
pub const ER_HEADER_H: f32 = 32.0;
/// Height of one column row in world units.
pub const ER_ROW_H: f32 = 22.0;
/// Maximum number of column rows shown while a card is collapsed.
pub const ER_COLLAPSED_COLS: usize = 12;
/// Horizontal gap between layers of a connected component.
pub const ER_COL_GAP: f32 = 64.0;
/// Vertical gap between successive cards in a layer.
pub const ER_ROW_GAP: f32 = 18.0;
/// Gap separating shelf-packed components and the isolated-table grid.
pub const ER_COMPONENT_GAP: f32 = 72.0;
/// Target shelf width used while packing connected components.
const ER_SHELF_WIDTH: f32 = 1600.0;
/// Number of barycenter ordering sweeps applied to every component.
const BARYCENTER_SWEEPS: usize = 4;

/// Height of a table card for `col_count` columns.
///
/// An expanded card shows every column. A collapsed card shows at most [`ER_COLLAPSED_COLS`]
/// columns plus one `+N more` footer row when more columns are hidden.
pub fn card_height(col_count: usize, expanded: bool) -> f32 {
    let visible_rows = if expanded || col_count <= ER_COLLAPSED_COLS {
        col_count
    } else {
        ER_COLLAPSED_COLS + 1
    };
    ER_HEADER_H + visible_rows as f32 * ER_ROW_H
}

/// Computes deterministic world-space top-left positions for every table in `schema`.
///
/// The result contains one entry per unique table id. The same schema and `expanded` set always
/// produce identical coordinates, regardless of the order in which the provider returned tables
/// or relationships.
pub fn layout_er_diagram(
    schema: &DiagramSchema,
    expanded: &HashSet<TableId>,
) -> HashMap<TableId, (f32, f32)> {
    let mut ids: Vec<TableId> = schema.tables.iter().map(|table| table.id.clone()).collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return HashMap::new();
    }

    let index_of: HashMap<TableId, usize> = ids
        .iter()
        .enumerate()
        .map(|(index, id)| (id.clone(), index))
        .collect();

    let mut col_counts = vec![0usize; ids.len()];
    for table in &schema.tables {
        if let Some(&index) = index_of.get(&table.id) {
            col_counts[index] = table.columns.len();
        }
    }

    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); ids.len()];
    let mut self_loops = vec![false; ids.len()];
    for relation in &schema.relations {
        let (Some(&from), Some(&to)) = (
            index_of.get(&relation.from_table),
            index_of.get(&relation.to_table),
        ) else {
            continue;
        };
        if from == to {
            self_loops[from] = true;
            continue;
        }
        adjacency[from].push(to);
        adjacency[to].push(from);
    }
    for neighbors in &mut adjacency {
        neighbors.sort_unstable();
        neighbors.dedup();
    }

    let mut visited = vec![false; ids.len()];
    let mut components: Vec<Vec<usize>> = Vec::new();
    let mut isolated: Vec<usize> = Vec::new();
    for start in 0..ids.len() {
        if visited[start] {
            continue;
        }
        let mut component = Vec::new();
        let mut queue = VecDeque::new();
        visited[start] = true;
        queue.push_back(start);
        while let Some(node) = queue.pop_front() {
            component.push(node);
            for &neighbor in &adjacency[node] {
                if !visited[neighbor] {
                    visited[neighbor] = true;
                    queue.push_back(neighbor);
                }
            }
        }
        component.sort_unstable();
        if component.len() == 1 && adjacency[start].is_empty() && !self_loops[start] {
            isolated.push(start);
        } else {
            components.push(component);
        }
    }

    // Components are already discovered in sorted-table order; keep an explicit deterministic
    // sort by their smallest table id as a guard against future traversal changes.
    components.sort_by_key(|component| component.first().copied().unwrap_or(usize::MAX));

    let mut positions: HashMap<TableId, (f32, f32)> = HashMap::with_capacity(ids.len());

    let mut packed_components: Vec<PlacedComponent> = Vec::with_capacity(components.len());
    for component in &components {
        packed_components.push(layout_component(
            component,
            &ids,
            &adjacency,
            &col_counts,
            expanded,
        ));
    }

    let mut cursor_x = 0.0_f32;
    let mut cursor_y = 0.0_f32;
    let mut shelf_height = 0.0_f32;
    let mut placed_component = false;
    let mut max_bottom = 0.0_f32;

    for component in packed_components {
        if placed_component && cursor_x > 0.0 && cursor_x + component.width > ER_SHELF_WIDTH {
            cursor_x = 0.0;
            cursor_y += shelf_height + ER_COMPONENT_GAP;
            shelf_height = 0.0;
        }
        for (node, x, y) in component.nodes {
            positions.insert(ids[node].clone(), (cursor_x + x, cursor_y + y));
        }
        cursor_x += component.width + ER_COMPONENT_GAP;
        shelf_height = shelf_height.max(component.height);
        max_bottom = max_bottom.max(cursor_y + component.height);
        placed_component = true;
    }

    if !isolated.is_empty() {
        let grid_top = if placed_component {
            max_bottom + ER_COMPONENT_GAP
        } else {
            0.0
        };
        let columns = ((isolated.len() as f64).sqrt().ceil() as usize).max(1);
        let cell_height = isolated
            .iter()
            .map(|&node| card_height(col_counts[node], expanded.contains(&ids[node])))
            .fold(0.0_f32, f32::max);
        for (slot, &node) in isolated.iter().enumerate() {
            let row = slot / columns;
            let column = slot % columns;
            let x = column as f32 * (ER_CARD_W + ER_COL_GAP);
            let y = grid_top + row as f32 * (cell_height + ER_ROW_GAP);
            positions.insert(ids[node].clone(), (x, y));
        }
    }

    positions
}

/// One connected component laid out relative to its own top-left corner.
struct PlacedComponent {
    /// `(table index, local x, local y)` entries.
    nodes: Vec<(usize, f32, f32)>,
    width: f32,
    height: f32,
}

fn layout_component(
    component: &[usize],
    ids: &[TableId],
    adjacency: &[Vec<usize>],
    col_counts: &[usize],
    expanded: &HashSet<TableId>,
) -> PlacedComponent {
    if component.is_empty() {
        return PlacedComponent {
            nodes: Vec::new(),
            width: 0.0,
            height: 0.0,
        };
    }

    // Highest degree first, tie-broken by the smallest `TableId` (indices are sorted by id).
    let root = *component
        .iter()
        .max_by(|&&left, &&right| {
            adjacency[left]
                .len()
                .cmp(&adjacency[right].len())
                .then_with(|| right.cmp(&left))
        })
        .expect("non-empty component has a root");

    let mut distances: HashMap<usize, usize> = HashMap::with_capacity(component.len());
    let mut queue = VecDeque::new();
    distances.insert(root, 0);
    queue.push_back(root);
    let mut max_layer = 0usize;
    while let Some(node) = queue.pop_front() {
        let layer = distances[&node];
        for &neighbor in &adjacency[node] {
            if let std::collections::hash_map::Entry::Vacant(entry) = distances.entry(neighbor) {
                let next_layer = layer + 1;
                max_layer = max_layer.max(next_layer);
                entry.insert(next_layer);
                queue.push_back(neighbor);
            }
        }
    }

    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_layer + 1];
    for &node in component {
        let layer = distances.get(&node).copied().unwrap_or(0);
        layers[layer].push(node);
    }
    for layer in &mut layers {
        layer.sort_unstable();
    }

    for sweep in 0..BARYCENTER_SWEEPS {
        let downward = sweep % 2 == 0;
        if layers.len() < 2 {
            break;
        }
        if downward {
            for layer_index in 1..layers.len() {
                reorder_layer(&mut layers, layer_index, layer_index - 1, adjacency);
            }
        } else {
            for layer_index in (0..layers.len() - 1).rev() {
                reorder_layer(&mut layers, layer_index, layer_index + 1, adjacency);
            }
        }
    }

    let mut nodes = Vec::with_capacity(component.len());
    let mut max_x = 0.0_f32;
    let mut max_y = 0.0_f32;
    for (layer_index, layer) in layers.iter().enumerate() {
        let x = layer_index as f32 * (ER_CARD_W + ER_COL_GAP);
        let mut y = 0.0_f32;
        for &node in layer {
            let height = card_height(col_counts[node], expanded.contains(&ids[node]));
            nodes.push((node, x, y));
            max_x = max_x.max(x + ER_CARD_W);
            max_y = max_y.max(y + height);
            y += height + ER_ROW_GAP;
        }
    }

    PlacedComponent {
        nodes,
        width: max_x,
        height: max_y,
    }
}

fn reorder_layer(
    layers: &mut [Vec<usize>],
    layer_index: usize,
    neighbor_layer_index: usize,
    adjacency: &[Vec<usize>],
) {
    let neighbor_positions: HashMap<usize, f32> = layers[neighbor_layer_index]
        .iter()
        .enumerate()
        .map(|(position, &node)| (node, position as f32))
        .collect();
    let mut keyed: Vec<(usize, f32, usize)> = layers[layer_index]
        .iter()
        .enumerate()
        .map(|(current_position, &node)| {
            let mut sum = 0.0_f32;
            let mut count = 0usize;
            for &neighbor in &adjacency[node] {
                if let Some(&position) = neighbor_positions.get(&neighbor) {
                    sum += position;
                    count += 1;
                }
            }
            let barycenter = if count > 0 {
                sum / count as f32
            } else {
                current_position as f32
            };
            (node, barycenter, current_position)
        })
        .collect();
    keyed.sort_by(|left, right| {
        left.1
            .total_cmp(&right.1)
            .then_with(|| left.0.cmp(&right.0))
            .then_with(|| left.2.cmp(&right.2))
    });
    layers[layer_index] = keyed.into_iter().map(|(node, _, _)| node).collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{DiagramColumn, DiagramRelation, DiagramTable, MAX_DIAGRAM_TABLES};

    fn table(id: &str, columns: usize) -> DiagramTable {
        DiagramTable {
            id: TableId {
                schema: "public".to_string(),
                name: id.to_string(),
            },
            columns: (0..columns)
                .map(|index| DiagramColumn {
                    name: format!("c{index}"),
                    sql_type: "text".to_string(),
                    is_pk: index == 0,
                    is_fk: false,
                    nullable: true,
                })
                .collect(),
        }
    }

    fn relation(from: &str, to: &str) -> DiagramRelation {
        DiagramRelation {
            name: format!("fk_{from}_{to}"),
            from_table: TableId {
                schema: "public".to_string(),
                name: from.to_string(),
            },
            from_columns: vec!["c0".to_string()],
            to_table: TableId {
                schema: "public".to_string(),
                name: to.to_string(),
            },
            to_columns: vec!["c0".to_string()],
        }
    }

    fn assert_no_overlaps(
        schema: &DiagramSchema,
        positions: &HashMap<TableId, (f32, f32)>,
        expanded: &HashSet<TableId>,
    ) {
        assert_eq!(
            positions.len(),
            schema.tables.len(),
            "every table must receive a position"
        );
        for (index, left) in schema.tables.iter().enumerate() {
            let (lx, ly) = positions[&left.id];
            let lh = card_height(left.columns.len(), expanded.contains(&left.id));
            assert!(lx.is_finite() && ly.is_finite());
            for right in schema.tables.iter().skip(index + 1) {
                let (rx, ry) = positions[&right.id];
                let rh = card_height(right.columns.len(), expanded.contains(&right.id));
                let overlaps_x = lx < rx + ER_CARD_W && lx + ER_CARD_W > rx;
                let overlaps_y = ly < ry + rh && ly + lh > ry;
                assert!(
                    !(overlaps_x && overlaps_y),
                    "tables {} and {} overlap: ({lx}, {ly}, {lh}) vs ({rx}, {ry}, {rh})",
                    left.id,
                    right.id
                );
            }
        }
    }

    #[test]
    fn card_height_models_collapsed_truncation() {
        assert_eq!(card_height(0, false), ER_HEADER_H);
        assert_eq!(card_height(3, false), ER_HEADER_H + 3.0 * ER_ROW_H);
        assert_eq!(
            card_height(ER_COLLAPSED_COLS, false),
            ER_HEADER_H + ER_COLLAPSED_COLS as f32 * ER_ROW_H
        );
        assert_eq!(
            card_height(ER_COLLAPSED_COLS + 5, false),
            ER_HEADER_H + (ER_COLLAPSED_COLS + 1) as f32 * ER_ROW_H,
            "collapsed cards add one +N more footer row"
        );
        assert_eq!(
            card_height(ER_COLLAPSED_COLS + 5, true),
            ER_HEADER_H + (ER_COLLAPSED_COLS + 5) as f32 * ER_ROW_H
        );
    }

    #[test]
    fn zero_overlaps_at_max_diagram_tables() {
        let mut tables = Vec::new();
        let mut relations = Vec::new();
        for index in 0..MAX_DIAGRAM_TABLES {
            tables.push(table(&format!("t{index:03}"), index % 18));
        }
        // Connected clusters, cycles, self-references and isolated tables all in one schema.
        for cluster in 0..12 {
            let base = cluster * 6;
            if base + 5 >= MAX_DIAGRAM_TABLES {
                break;
            }
            relations.push(relation(
                &format!("t{base:03}"),
                &format!("t{:03}", base + 1),
            ));
            relations.push(relation(
                &format!("t{:03}", base + 1),
                &format!("t{:03}", base + 2),
            ));
            relations.push(relation(
                &format!("t{:03}", base + 2),
                &format!("t{base:03}"),
            ));
            relations.push(relation(
                &format!("t{:03}", base + 3),
                &format!("t{:03}", base + 4),
            ));
            relations.push(relation(
                &format!("t{:03}", base + 4),
                &format!("t{:03}", base + 4),
            ));
        }
        let mut schema = DiagramSchema {
            tables,
            relations,
            truncated: false,
        };
        schema.relations.dedup();
        let expanded = HashSet::new();
        let positions = layout_er_diagram(&schema, &expanded);
        assert_no_overlaps(&schema, &positions, &expanded);

        // Expanded cards with many columns must still never overlap.
        let expanded: HashSet<TableId> = schema
            .tables
            .iter()
            .filter(|table| table.columns.len() > ER_COLLAPSED_COLS)
            .map(|table| table.id.clone())
            .take(20)
            .collect();
        let positions = layout_er_diagram(&schema, &expanded);
        assert_no_overlaps(&schema, &positions, &expanded);
    }

    #[test]
    fn handles_fk_cycles_self_references_and_isolated_tables() {
        let schema = DiagramSchema {
            tables: vec![
                table("a", 3),
                table("b", 3),
                table("c", 3),
                table("self_ref", 4),
                table("lonely", 2),
            ],
            relations: vec![
                relation("a", "b"),
                relation("b", "c"),
                relation("c", "a"),
                relation("self_ref", "self_ref"),
            ],
            truncated: false,
        };
        let expanded = HashSet::new();
        let positions = layout_er_diagram(&schema, &expanded);
        assert_no_overlaps(&schema, &positions, &expanded);

        // The self-referencing table is a connected component, so it sits above the isolated grid.
        let self_pos = positions[&TableId {
            schema: "public".to_string(),
            name: "self_ref".to_string(),
        }];
        let lonely_pos = positions[&TableId {
            schema: "public".to_string(),
            name: "lonely".to_string(),
        }];
        assert!(
            lonely_pos.1 >= self_pos.1 + card_height(4, false) + ER_COMPONENT_GAP - 0.001,
            "isolated grid must start below connected components"
        );
    }

    #[test]
    fn isolated_tables_form_a_neat_grid() {
        let tables: Vec<DiagramTable> = (0..5)
            .map(|index| table(&format!("iso{index}"), 2 + index % 3))
            .collect();
        let schema = DiagramSchema {
            tables,
            relations: Vec::new(),
            truncated: false,
        };
        let expanded = HashSet::new();
        let positions = layout_er_diagram(&schema, &expanded);
        assert_no_overlaps(&schema, &positions, &expanded);

        let columns = 3usize; // ceil(sqrt(5))
        let col_pitch = ER_CARD_W + ER_COL_GAP;
        let first = positions[&schema.tables[0].id];
        let second = positions[&schema.tables[1].id];
        let third = positions[&schema.tables[2].id];
        let fourth = positions[&schema.tables[3].id];
        assert_eq!(first, (0.0, 0.0));
        assert!((second.0 - col_pitch).abs() < 1e-4);
        assert_eq!(first.1, second.1);
        assert!((third.0 - 2.0 * col_pitch).abs() < 1e-4);
        assert_eq!(first.1, third.1);
        assert_eq!(fourth.0, 0.0);
        assert!(fourth.1 > first.1);
        assert_eq!(columns, 3);
    }

    #[test]
    fn layout_is_deterministic_across_runs_and_table_order() {
        let mut tables = vec![
            table("users", 4),
            table("orders", 5),
            table("items", 3),
            table("audit", 2),
            table("lonely_a", 1),
            table("lonely_b", 1),
        ];
        let relations = vec![
            relation("orders", "users"),
            relation("items", "orders"),
            relation("users", "items"),
            relation("audit", "audit"),
        ];
        let schema = DiagramSchema {
            tables: tables.clone(),
            relations: relations.clone(),
            truncated: false,
        };
        let mut shuffled = DiagramSchema {
            tables: {
                tables.reverse();
                tables
            },
            relations,
            truncated: false,
        };
        shuffled.relations.reverse();

        let expanded: HashSet<TableId> = HashSet::new();
        let first = layout_er_diagram(&schema, &expanded);
        let second = layout_er_diagram(&schema, &expanded);
        let reordered = layout_er_diagram(&shuffled, &expanded);
        assert_eq!(first, second, "repeated runs must be identical");
        assert_eq!(
            first, reordered,
            "table and relation order must not affect coordinates"
        );
    }

    #[test]
    fn barycenter_ordering_keeps_parallel_branches_from_crossing() {
        let schema = DiagramSchema {
            tables: vec![
                table("root", 2),
                table("left", 2),
                table("middle", 2),
                table("right", 2),
                table("left_child", 2),
                table("middle_child", 2),
                table("right_child", 2),
            ],
            relations: vec![
                relation("root", "left"),
                relation("root", "middle"),
                relation("root", "right"),
                relation("left", "left_child"),
                relation("middle", "middle_child"),
                relation("right", "right_child"),
            ],
            truncated: false,
        };
        let positions = layout_er_diagram(&schema, &HashSet::new());
        let left = positions[&TableId {
            schema: "public".to_string(),
            name: "left".to_string(),
        }];
        let right = positions[&TableId {
            schema: "public".to_string(),
            name: "right".to_string(),
        }];
        let left_child = positions[&TableId {
            schema: "public".to_string(),
            name: "left_child".to_string(),
        }];
        let right_child = positions[&TableId {
            schema: "public".to_string(),
            name: "right_child".to_string(),
        }];
        assert!((left.0 - right.0).abs() < 1e-4);
        assert!((left_child.0 - right_child.0).abs() < 1e-4);
        assert_eq!(
            (left.1 < right.1),
            (left_child.1 < right_child.1),
            "children must keep the vertical order of their parents"
        );
    }
}
