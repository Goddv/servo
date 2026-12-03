/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::ns;
use indexmap::IndexSet;
use js::context::{JSContext, NoGC};
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLAllCollectionBinding::HTMLAllCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::codegen::UnionTypes::HTMLCollectionOrElement;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::{CollectionFilter, HTMLCollection};
use crate::dom::node::Node;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct HTMLAllCollection {
    reflector_: Reflector,
    elements: Dom<HTMLCollection>,
}

impl HTMLAllCollection {
    pub(crate) fn new(cx: &mut JSContext, window: &Window, root: &Node) -> DomRoot<Self> {
        let elements = HTMLCollection::new_with_filter_fn(cx, window, root, |_, _| true);
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                elements: Dom::from_ref(&*elements),
            }),
            window,
        )
    }
}

/// <https://html.spec.whatwg.org/multipage/#all-named-elements>
fn all_name(element: &Element) -> Option<Atom> {
    if element.namespace() == &ns!(html) &&
        matches!(
            element.local_name().as_ref(),
            "a" | "button" |
                "embed" |
                "form" |
                "frame" |
                "frameset" |
                "iframe" |
                "img" |
                "input" |
                "map" |
                "meta" |
                "object" |
                "select" |
                "textarea"
        )
    {
        element.get_name()
    } else {
        None
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct AllNamedFilter(#[no_trace] Atom);

impl AllNamedFilter {
    fn matches(&self, element: &Element) -> bool {
        element.get_id().is_some_and(|id| id == self.0) ||
            all_name(element).is_some_and(|name| name == self.0)
    }
}

impl CollectionFilter for AllNamedFilter {
    fn filter(&self, element: &Element, _: &Node) -> bool {
        self.matches(element)
    }
}

impl HTMLAllCollectionMethods<crate::DomTypeHolder> for HTMLAllCollection {
    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.elements.Length(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-all-indexed>
    fn IndexedGetter(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.elements.Item(cx, index)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-nameditem>
    fn NamedItem(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        if name.is_empty() {
            return None;
        }

        let filter = AllNamedFilter(Atom::from(name));
        {
            let mut matches = self
                .elements
                .elements_iter(cx.no_gc())
                .filter(|element| filter.matches(element));
            let first = matches.next()?;
            if matches.next().is_none() {
                return Some(HTMLCollectionOrElement::Element(first.as_rooted()));
            }
        }

        let root = self.elements.root_node();
        let document = root.owner_doc();
        Some(HTMLCollectionOrElement::HTMLCollection(
            HTMLCollection::create(cx, document.window(), &root, Box::new(filter)),
        ))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-item>
    fn Item(
        &self,
        cx: &mut JSContext,
        name_or_index: Option<DOMString>,
    ) -> Option<HTMLCollectionOrElement> {
        let value = name_or_index?;
        {
            let name = value.str();
            if let Ok(index) = name.parse::<u32>() &&
                index != u32::MAX &&
                index.to_string() == *name
            {
                return self
                    .IndexedGetter(cx, index)
                    .map(HTMLCollectionOrElement::Element);
            }
        }
        self.NamedItem(cx, value)
    }

    /// <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface>
    fn NamedGetter(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.NamedItem(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface>
    fn SupportedPropertyNames(&self, no_gc: &NoGC) -> Vec<DOMString> {
        let mut names = IndexSet::new();
        for element in self.elements.elements_iter(no_gc) {
            names.extend(element.get_id().into_iter().chain(all_name(&element)));
        }
        names
            .into_iter()
            .filter(|name| !name.is_empty())
            .map(|name| TracedDOMString::from(name).root())
            .collect()
    }
}
