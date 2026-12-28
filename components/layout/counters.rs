/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Counters, which number list items and other generated content.
//! <https://drafts.csswg.org/css-lists/#auto-numbering>
//!
//! A counter depends on everything that comes before it in the document, but boxes are built in
//! parallel and often only for the part of the document that changed. A pass of its own therefore
//! goes through the whole flat tree and notes the counters wherever generated content might show
//! them. It runs when the first box that shows a counter is built. From then on it runs again
//! whenever boxes are about to change, and dirties the elements that show an outdated value.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use layout_api::{
    LayoutDamage, LayoutElement, LayoutElementType, LayoutNode, LayoutNodeType, PseudoElementChain,
    list_item_counter_start,
};
use rustc_hash::FxHashMap;
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use smallvec::SmallVec;
use style::counter_style::CounterStyle;
use style::dom::{OpaqueNode, TElement};
use style::properties::ComputedValues;
use style::selector_parser::{PseudoElement, RestyleDamage};
use style::values::CustomIdent;
use style::values::generics::counters::{Content, ContentItem};
use stylo_atoms::Atom;
use web_atoms::{LocalName, local_name, ns};

use crate::context::LayoutContext;
use crate::counter_styles::generate_counter_representation;
use crate::relative_selectors::note_dirty_ancestors;

/// The counter that every list item increments.
/// <https://drafts.csswg.org/css-lists/#list-item-counter>
pub(crate) static LIST_ITEM: LazyLock<CustomIdent> =
    LazyLock::new(|| CustomIdent(Atom::from("list-item")));

/// The text of a `counter()` in the content of a pseudo-element.
/// <https://drafts.csswg.org/css-lists/#funcdef-counter>
pub(crate) fn counter(
    context: &LayoutContext,
    node: ServoLayoutNode<'_>,
    name: &CustomIdent,
    counter_style: &CounterStyle,
) -> String {
    // The others look the same for every value.
    let value = if counter_style.is_bullet() {
        0
    } else {
        let counters = context.counter_values().shown_at(node, name);
        counters.last().copied().unwrap_or_default()
    };
    generate_counter_representation(counter_style, value)
}

/// The text of a `counters()` in the content of a pseudo-element.
/// <https://drafts.csswg.org/css-lists/#funcdef-counters>
pub(crate) fn counters(
    context: &LayoutContext,
    node: ServoLayoutNode<'_>,
    name: &CustomIdent,
    separator: &str,
    counter_style: &CounterStyle,
) -> String {
    let counters = context.counter_values().shown_at(node, name);
    let representations: Vec<_> = counters
        .iter()
        .map(|value| generate_counter_representation(counter_style, *value))
        .collect();
    representations.join(separator)
}

/// The values of all counters, wherever the generated content of a document might show them.
pub(crate) struct CounterValues(FxHashMap<(OpaqueNode, PseudoElementChain), CountersInScope>);

/// The counters that the content of one pseudo-element might show.
struct CountersInScope {
    /// The name and value of each, from the outermost to the innermost.
    counters: SmallVec<[(CustomIdent, i32); 2]>,
    /// Whether a box does show one of them, so that it is outdated once they change.
    is_shown: AtomicBool,
}

impl CounterValues {
    pub(crate) fn of_document(root: ServoLayoutNode<'_>) -> Self {
        Self::count(root, None).0
    }

    /// Count again if boxes below the dirty root are about to change. If boxes elsewhere show
    /// outdated values, dirty their elements and make the root of the document the dirty root.
    #[expect(unsafe_code)]
    pub(crate) fn update<'dom>(
        self: Arc<Self>,
        root: ServoLayoutNode<'dom>,
        dirty_root: &mut ServoLayoutNode<'dom>,
    ) -> Arc<Self> {
        if !has_box_damage(*dirty_root) {
            return self;
        }
        let (values, outdated_nodes) = Self::count(root, Some(&self));
        let outdated_elements = outdated_nodes.iter().filter_map(LayoutNode::as_element);
        for (index, element) in outdated_elements.enumerate() {
            if index == 0 {
                // From here on, every dirty element can be reached from the root.
                if let Some(dirty_root) = dirty_root.as_element() {
                    note_dirty_ancestors(unsafe { dirty_root.dangerous_style_element() });
                }
                *dirty_root = root;
            }
            element
                .element_data_mut()
                .damage
                .insert(RestyleDamage::from(LayoutDamage::DescendantHasBoxDamage));
            note_dirty_ancestors(unsafe { element.dangerous_style_element() });
        }
        Arc::new(values)
    }

    /// Whether any box shows a counter. If not, there is no need to count again before one does.
    pub(crate) fn are_shown(&self) -> bool {
        self.0
            .values()
            .any(|counters| counters.is_shown.load(Ordering::Relaxed))
    }

    /// The values of all counters with this name in scope of a pseudo-element, whose box is about
    /// to show them. The outermost one is first.
    fn shown_at(&self, node: ServoLayoutNode<'_>, name: &CustomIdent) -> SmallVec<[i32; 2]> {
        let Some(in_scope) = self.0.get(&key(node)) else {
            return SmallVec::new();
        };
        in_scope.is_shown.store(true, Ordering::Relaxed);
        let counters = in_scope.counters.iter();
        counters
            .filter(|(other_name, _)| other_name == name)
            .map(|(_, value)| *value)
            .collect()
    }

    /// Returns the values and the nodes whose boxes show a different value from before.
    fn count<'dom>(
        root: ServoLayoutNode<'dom>,
        before: Option<&Self>,
    ) -> (Self, Vec<ServoLayoutNode<'dom>>) {
        let mut traversal = CounterTraversal::default();
        traversal.traverse_element(root, 0);

        let starts = traversal.reversed_starts;
        let mut outdated_nodes = Vec::new();
        let values = traversal.uses.into_iter().map(|(node, counters)| {
            let counters = counters
                .into_iter()
                .map(|counter| {
                    let start = counter.start.map_or(0, |start| starts[start].value());
                    let value = (start + counter.value).clamp(i32::MIN.into(), i32::MAX.into());
                    (counter.name, value as i32)
                })
                .collect();
            let is_shown = before
                .and_then(|before| before.0.get(&key(node)))
                .filter(|before| before.is_shown.load(Ordering::Relaxed))
                .inspect(|before| {
                    if before.counters != counters {
                        outdated_nodes.push(node);
                    }
                })
                .is_some();
            let in_scope = CountersInScope {
                counters,
                is_shown: AtomicBool::new(is_shown),
            };
            (key(node), in_scope)
        });
        (Self(values.collect()), outdated_nodes)
    }
}

fn key(node: ServoLayoutNode<'_>) -> (OpaqueNode, PseudoElementChain) {
    (node.opaque(), node.pseudo_element_chain())
}

/// Whether building the box tree again below the dirty root will replace any box. Anything that
/// has an effect on counters does.
#[expect(unsafe_code)]
fn has_box_damage(node: ServoLayoutNode<'_>) -> bool {
    let Some((element, style_data)) = node
        .as_element()
        .and_then(|element| Some((element, element.style_data()?)))
    else {
        return false;
    };
    {
        let element_data = style_data.element_data.borrow();
        let damage = LayoutDamage::from(element_data.damage);
        if damage.contains(LayoutDamage::DescendantHasBoxDamage) {
            return true;
        }
        if element_data.styles.is_display_none() {
            return false;
        }
    }
    unsafe { element.dangerous_style_element() }.has_dirty_descendants()
        && node.flat_tree_children().any(has_box_damage)
}

/// <https://drafts.csswg.org/css-lists/#css-counters-set>
#[derive(Clone)]
struct Counter {
    name: CustomIdent,
    value: i64,
    is_reversed: bool,
    /// The depth in the tree of the element or pseudo-element that created this counter. Its later
    /// siblings and all descendants of these elements inherit the counter.
    depth: usize,
    /// For a reversed counter that doesn't specify where it starts, the index of that start in
    /// [`CounterTraversal::reversed_starts`]. The value is relative to it.
    start: Option<usize>,
}

/// Where a reversed counter starts, so that a list that counts down by one ends at one.
/// <https://drafts.csswg.org/css-lists/#instantiating-counters>
#[derive(Default)]
struct ReversedStart {
    sum: i64,
    last_nonzero_increment_negated: i64,
}

impl ReversedStart {
    fn value(&self) -> i64 {
        self.sum + self.last_nonzero_increment_negated
    }
}

#[derive(Default)]
struct CounterTraversal<'dom> {
    /// The counters of the current element, from the outermost to the innermost.
    /// <https://drafts.csswg.org/css-lists/#css-counters-set>
    in_scope: Vec<Counter>,
    /// How many of these are outside of the innermost element with style containment. What is in
    /// that element can show them, but doesn't change them.
    /// <https://drafts.csswg.org/css-contain/#containment-style>
    contained: usize,
    /// How many HTML lists the current element is in.
    lists: usize,
    reversed_starts: Vec<ReversedStart>,
    uses: Vec<(ServoLayoutNode<'dom>, SmallVec<[Counter; 2]>)>,
}

impl<'dom> CounterTraversal<'dom> {
    fn traverse_element(&mut self, node: ServoLayoutNode<'dom>, depth: usize) {
        let Some(element) = node.as_element() else {
            return;
        };
        let has_box;
        let has_contents;
        let outer_contained = self.contained;
        {
            let Some(style_data) = element.style_data() else {
                return;
            };
            let element_data = style_data.element_data.borrow();
            let Some(style) = element_data.styles.get_primary() else {
                return;
            };
            let display = style.get_box().display;
            if display.is_none() {
                return;
            }
            has_box = !display.is_contents();
            has_contents = !has_box || !is_replaced(node, style);
            if has_box {
                self.enter(element, style, depth);
                // TODO: So does `contain: style`, which is not supported yet.
                if style.get_box().container_type.is_size_container_type() {
                    self.contained = self.in_scope.len();
                }
            }
        }

        if has_contents {
            // What is in an element without a box takes the place of that element.
            let depth = depth + usize::from(has_box);
            self.traverse_pseudo_element(element, PseudoElement::Before, depth);
            for child in node.flat_tree_children() {
                self.traverse_element(child, depth);
            }
            self.traverse_pseudo_element(element, PseudoElement::After, depth);
        }

        self.contained = outer_contained;
        if has_box {
            self.leave(element, depth);
        }
    }

    fn traverse_pseudo_element(
        &mut self,
        element: ServoLayoutElement<'dom>,
        pseudo_element: PseudoElement,
        depth: usize,
    ) {
        let element_data = element.element_data();
        let Some(style) = element_data.styles.pseudos.get(&pseudo_element) else {
            return;
        };
        let Content::Items(content) = &style.get_counters().content else {
            return;
        };
        let Some(pseudo_element) = element.with_pseudo(pseudo_element) else {
            return;
        };
        let display = style.get_box().display;
        if content.items.is_empty() || display.is_none() {
            return;
        }
        if !display.is_contents() {
            self.enter(pseudo_element, style, depth);
        }

        let names: SmallVec<[&CustomIdent; 1]> = content
            .items
            .iter()
            .filter_map(|item| match item {
                ContentItem::Counter(name, _) | ContentItem::Counters(name, ..) => Some(name),
                _ => None,
            })
            .collect();
        if names.is_empty() {
            return;
        }
        for name in &names {
            if self.find(name).is_none() {
                self.instantiate(name, 0, false, depth);
            }
        }
        self.record_use(pseudo_element, |name| names.contains(&name));
    }

    /// Do what an element or pseudo-element does to the counters. Only those that have a box do.
    /// <https://drafts.csswg.org/css-lists/#counters-without-boxes>
    fn enter(&mut self, element: ServoLayoutElement<'dom>, style: &ComputedValues, depth: usize) {
        let is_list_item = style.get_box().display.is_list_item();
        let properties = style.get_counters();
        let mut resets_list_item = false;
        for reset in properties.counter_reset.iter() {
            self.instantiate(&reset.name, reset.value, reset.is_reversed, depth);
            resets_list_item |= reset.name == *LIST_ITEM;
        }
        // The style sheets of many pages replace the `counter-reset` of lists to number the items
        // in their own way. This doesn't turn off the numbers of HTML in other browsers.
        // <https://html.spec.whatwg.org/multipage/#list-owner>
        if is_list(element) {
            self.lists += 1;
            if !resets_list_item {
                let (start, is_reversed) = list_start(element);
                self.instantiate(&LIST_ITEM, start, is_reversed, depth);
            }
        } else if is_list_item && self.lists == 0 && is_html_element(element, &local_name!("li")) {
            // Without a list, the items of each parent have numbers of their own.
            let innermost = self.find(&LIST_ITEM);
            if innermost.is_some_and(|index| self.in_scope[index].depth < depth) {
                self.instantiate(&LIST_ITEM, 0, false, depth);
            }
        }

        let is_set =
            |name: &CustomIdent| properties.counter_set.iter().any(|set| set.name == *name);
        for increment in properties.counter_increment.iter() {
            let name = &increment.name;
            self.increment(name, Some(increment.value), is_set(name), depth);
        }
        if is_list_item
            && !properties
                .counter_increment
                .iter()
                .any(|increment| increment.name == *LIST_ITEM)
        {
            self.increment(&LIST_ITEM, None, is_set(&LIST_ITEM), depth);
        }
        for set in properties.counter_set.iter() {
            self.set(&set.name, set.value, depth);
        }

        // The style of a marker is only computed when its box is built, so it is unknown here
        // which counters it shows.
        if is_list_item && let Some(marker) = element.with_pseudo(PseudoElement::Marker) {
            self.record_use(marker, |_| true);
        }
    }

    /// Forget the counters whose scope ends with an element.
    fn leave(&mut self, element: ServoLayoutElement<'dom>, depth: usize) {
        while self
            .in_scope
            .last()
            .is_some_and(|counter| counter.depth > depth)
        {
            self.in_scope.pop();
        }
        // The later siblings inherit the counters of this element. But the items that come after a
        // list don't belong to it.
        if is_list(element) {
            self.lists -= 1;
            if let Some(index) = self.find(&LIST_ITEM) {
                self.in_scope.remove(index);
            }
        }
    }

    /// <https://drafts.csswg.org/css-lists/#instantiate-counter>
    fn instantiate(&mut self, name: &CustomIdent, value: i32, is_reversed: bool, depth: usize) {
        // Replace the counter of a sibling, or an earlier one of this element.
        if let Some(index) = self.find(name)
            && self.in_scope[index].depth == depth
        {
            self.in_scope.remove(index);
        }
        let start = (is_reversed && value == i32::MIN).then(|| {
            self.reversed_starts.push(ReversedStart::default());
            self.reversed_starts.len() - 1
        });
        self.in_scope.push(Counter {
            name: name.clone(),
            value: if start.is_some() { 0 } else { value.into() },
            is_reversed,
            depth,
            start,
        });
    }

    fn find(&self, name: &CustomIdent) -> Option<usize> {
        self.in_scope
            .iter()
            .rposition(|counter| counter.name == *name)
    }

    /// The counter that is changed by an element with this depth.
    fn find_or_instantiate(&mut self, name: &CustomIdent, depth: usize) -> usize {
        match self.find(name) {
            Some(index) if index >= self.contained => index,
            _ => {
                self.instantiate(name, 0, false, depth);
                self.in_scope.len() - 1
            },
        }
    }

    /// Increment a counter by the given value, or by the default for list items.
    fn increment(
        &mut self,
        name: &CustomIdent,
        value: Option<i32>,
        is_set_as_well: bool,
        depth: usize,
    ) {
        let index = self.find_or_instantiate(name, depth);
        let counter = &mut self.in_scope[index];
        let value = value.map_or(if counter.is_reversed { -1 } else { 1 }, i64::from);
        if let Some(start) = counter.start {
            let start = &mut self.reversed_starts[start];
            if value != 0 {
                start.last_nonzero_increment_negated = -value;
            }
            if !is_set_as_well {
                start.sum -= value;
            }
            counter.value += value;
        } else if i32::try_from(counter.value + value).is_ok() {
            counter.value += value;
        }
    }

    fn set(&mut self, name: &CustomIdent, value: i32, depth: usize) {
        let index = self.find_or_instantiate(name, depth);
        let counter = &mut self.in_scope[index];
        counter.value = value.into();
        if let Some(start) = counter.start.take() {
            self.reversed_starts[start].sum += counter.value;
        }
    }

    fn record_use(
        &mut self,
        element: ServoLayoutElement<'dom>,
        may_show: impl Fn(&CustomIdent) -> bool,
    ) {
        let counters = self.in_scope.iter();
        let counters = counters.filter(|counter| may_show(&counter.name)).cloned();
        self.uses.push((element.as_node(), counters.collect()));
    }
}

fn is_html_element(element: ServoLayoutElement<'_>, name: &LocalName) -> bool {
    element.local_name() == name
        && element.pseudo_element_chain().is_empty()
        && element.is_html_element_in_html_document()
}

fn is_list(element: ServoLayoutElement<'_>) -> bool {
    [local_name!("ol"), local_name!("ul"), local_name!("menu")]
        .iter()
        .any(|name| is_html_element(element, name))
}

/// The value with which the numbers of a list start, and whether they are reversed.
fn list_start(element: ServoLayoutElement<'_>) -> (i32, bool) {
    if !is_html_element(element, &local_name!("ol")) {
        return (0, false);
    }
    let start = element.attribute_as_str(&ns!(), &local_name!("start"));
    let is_reversed = element
        .attribute(&ns!(), &local_name!("reversed"))
        .is_some();
    let value = list_item_counter_start(start, is_reversed);
    (value.unwrap_or_default(), is_reversed)
}

/// Whether an element is drawn as a whole, so that there are no boxes for what it contains.
fn is_replaced(node: ServoLayoutNode<'_>, style: &ComputedValues) -> bool {
    matches!(
        node.type_id(),
        Some(LayoutNodeType::Element(
            LayoutElementType::HTMLCanvasElement
                | LayoutElementType::HTMLIFrameElement
                | LayoutElementType::HTMLImageElement
                | LayoutElementType::HTMLMediaElement
                | LayoutElementType::SVGImageElement
                | LayoutElementType::SVGSVGElement
        ))
    ) || matches!(
        &style.get_counters().content,
        Content::Items(content) if matches!(content.items.as_slice(), [ContentItem::Image(_)])
    )
}
