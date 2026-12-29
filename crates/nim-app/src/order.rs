//! The order the instances are shown in, which the person sets by dragging them
//! among the previews, in the list or in the sidebar. It is kept in the manager's
//! settings.

use eframe::egui;

/// Sorts `items` by where their names stand in `order`. Items `order` does not
/// name (instances added since) follow, in the order they came in.
pub fn arrange<T>(items: &mut [T], order: &[String], name: impl Fn(&T) -> &str) {
    // A stable sort: the items not named keep their order among themselves.
    items.sort_by_key(|item| {
        order
            .iter()
            .position(|n| n == name(item))
            .unwrap_or(usize::MAX)
    });
}

/// `names` with `dragged` moved to just before `target`, or just after it when
/// `after`; `None` when that changes nothing or either name is not there.
pub fn moved(names: &[String], dragged: &str, target: &str, after: bool) -> Option<Vec<String>> {
    if dragged == target {
        return None;
    }
    let mut out: Vec<String> = names.to_vec();
    let from = out.iter().position(|n| n == dragged)?;
    let item = out.remove(from);
    let at = out.iter().position(|n| n == target)? + usize::from(after);
    out.insert(at, item);
    (out != names).then_some(out)
}

/// The slot nearest to `pointer` among `slots` (rectangles on screen, in order).
pub fn nearest(slots: &[egui::Rect], pointer: egui::Pos2) -> Option<usize> {
    (0..slots.len()).min_by(|&a, &b| {
        slots[a]
            .distance_sq_to_pos(pointer)
            .total_cmp(&slots[b].distance_sq_to_pos(pointer))
    })
}

/// Where item `index` shows while the item at `from` is carried to slot `to`:
/// the others close the gap it left and open one at `to`.
pub fn slot_of(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        return to;
    }
    let among_others = if index < from { index } else { index - 1 };
    if among_others < to {
        among_others
    } else {
        among_others + 1
    }
}

/// The item at `from` among `names` dropped at slot `to`, as a move next to
/// another: the name moved, the one it goes next to, and whether after it.
/// `None` when it lands where it was.
pub fn landing(names: &[String], from: usize, to: usize) -> Option<(String, String, bool)> {
    if from == to || from >= names.len() || to >= names.len() {
        return None;
    }
    let others: Vec<&String> = names
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != from)
        .map(|(_, n)| n)
        .collect();
    let (target, after) = match others.get(to) {
        Some(next) => (*next, false),
        None => (*others.last()?, true),
    };
    Some((names[from].clone(), target.clone(), after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Rect, pos2, vec2};

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn arranges_by_the_saved_order_with_new_ones_last() {
        let mut items = names(&["a", "b", "c", "d"]);
        arrange(&mut items, &names(&["c", "gone", "a"]), String::as_str);
        assert_eq!(items, names(&["c", "a", "b", "d"]));
        let mut items = names(&["a", "b"]);
        arrange(&mut items, &[], String::as_str);
        assert_eq!(
            items,
            names(&["a", "b"]),
            "no saved order keeps the service's"
        );
    }

    #[test]
    fn moves_before_or_after_the_target() {
        let list = names(&["a", "b", "c", "d"]);
        assert_eq!(
            moved(&list, "d", "b", false),
            Some(names(&["a", "d", "b", "c"]))
        );
        assert_eq!(
            moved(&list, "a", "c", true),
            Some(names(&["b", "c", "a", "d"]))
        );
        assert_eq!(
            moved(&list, "a", "d", true),
            Some(names(&["b", "c", "d", "a"]))
        );
        assert_eq!(
            moved(&list, "d", "a", false),
            Some(names(&["d", "a", "b", "c"]))
        );
        assert_eq!(moved(&list, "b", "c", false), None, "already there");
        assert_eq!(moved(&list, "b", "a", true), None, "already there");
        assert_eq!(moved(&list, "b", "b", true), None);
        assert_eq!(moved(&list, "x", "b", true), None);
        assert_eq!(moved(&list, "b", "x", true), None);
    }

    #[test]
    fn carrying_shifts_the_others() {
        // Carry the first of four to the third slot: b and c move up one.
        let shown: Vec<usize> = (0..4).map(|i| slot_of(i, 0, 2)).collect();
        assert_eq!(shown, [2, 0, 1, 3]);
        // Carry the last to the front: the rest move along one.
        let shown: Vec<usize> = (0..4).map(|i| slot_of(i, 3, 0)).collect();
        assert_eq!(shown, [1, 2, 3, 0]);
        let shown: Vec<usize> = (0..4).map(|i| slot_of(i, 1, 1)).collect();
        assert_eq!(shown, [0, 1, 2, 3]);
    }

    #[test]
    fn landing_is_a_move_next_to_another() {
        let list = names(&["a", "b", "c", "d"]);
        for from in 0..4 {
            for to in 0..4 {
                let Some((dragged, target, after)) = landing(&list, from, to) else {
                    assert_eq!(from, to);
                    continue;
                };
                let moved = moved(&list, &dragged, &target, after).unwrap();
                // Where the drag showed it is where it ends up.
                let shown: Vec<usize> = (0..4).map(|i| slot_of(i, from, to)).collect();
                for (i, name) in list.iter().enumerate() {
                    assert_eq!(moved[shown[i]], *name, "{from} -> {to}");
                }
            }
        }
    }

    #[test]
    fn nearest_slot() {
        let slots = [
            Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 50.0)),
            Rect::from_min_size(pos2(110.0, 0.0), vec2(100.0, 50.0)),
        ];
        assert_eq!(nearest(&slots, pos2(180.0, 20.0)), Some(1));
        assert_eq!(nearest(&slots, pos2(-50.0, 400.0)), Some(0));
        assert_eq!(nearest(&[], pos2(0.0, 0.0)), None);
    }
}
