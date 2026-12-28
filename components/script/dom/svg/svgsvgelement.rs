/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use atomic_refcell::AtomicRefCell;
use base64::Engine as _;
use cssparser::Parser;
use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::{SVGElementData, SvgPaint, SvgPaintSnapshot, SvgRootPaint};
use servo_url::ServoUrl;
use style::attr::{AttrValue, parse_double};
use style::color::{AbsoluteColor, ColorSpace};
use style::parser::ParserContext;
use style::str::char_is_whitespace;
use style::stylesheets::Origin;
use style::values::specified::LengthPercentage;
use style_traits::{ParsingMode, ToCss};
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::CSSStyleDeclarationBinding::CSSStyleDeclarationMethods;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::ElementBinding::ElementMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::SVGElementBinding::SVGElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::console::Console;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    ChildrenMutation, CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext,
};
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;

fn svg_color_to_css(color: AbsoluteColor) -> String {
    let color = color.to_color_space(ColorSpace::Srgb);
    let byte = |component: f32| (component.clamp(0.0, 1.0) * 255.0).round() as u8;
    AbsoluteColor::srgb_legacy(
        byte(color.components.0),
        byte(color.components.1),
        byte(color.components.2),
        color.alpha.clamp(0.0, 1.0),
    )
    .to_css_string()
}

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    viewbox_ratio: Cell<Option<f32>>,
    // The XML source of subtree rooted at this SVG element, serialized into
    // a base64 encoded `data:` url. This is cached to avoid recomputation
    // on each layout and must be invalidated when the subtree changes.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<ServoUrl, ()>>>,
    #[no_trace]
    #[ignore_malloc_size_of = "SVG paint snapshot is shared with layout"]
    serialized_paint: AtomicRefCell<Option<Arc<SvgPaintSnapshot>>>,
    /// Whether the subtree changed since it was serialized. The serialized image stays
    /// in use until layout asks for a new one, so that there is always one to paint.
    needs_serialization: Cell<bool>,
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            viewbox_ratio: Default::default(),
            cached_serialized_data_url: Default::default(),
            serialized_paint: Default::default(),
            needs_serialization: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_weak_referenceable_node_with_proto(
            cx,
            Rc::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    pub(crate) fn serialize_and_cache_subtree(
        &self,
        cx: &mut JSContext,
        paint: Arc<SvgPaintSnapshot>,
    ) {
        self.needs_serialization.set(false);
        *self.serialized_paint.borrow_mut() = Some(paint.clone());

        let previous = self.cached_serialized_data_url.borrow_mut().take();
        let serialized = self.serialize_subtree(cx, &paint);
        // The rasterized image of the previous source is kept by the image cache until
        // the new one can replace it. Only the source itself is no longer needed.
        if let Some(Ok(previous)) = previous &&
            serialized.as_ref() != Ok(&previous)
        {
            self.evict_serialized_source(&previous);
        }
        *self.cached_serialized_data_url.borrow_mut() = Some(serialized);
    }

    fn serialize_subtree(
        &self,
        cx: &mut JSContext,
        paint: &SvgPaintSnapshot,
    ) -> Result<ServoUrl, ()> {
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = Node::clone(
            cx,
            self.upcast(),
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            return Err(());
        }

        let svg = cloned_node
            .downcast::<SVGElement>()
            .expect("cloned SVG root");
        Self::copy_root_paint(cx, svg, paint.root)?;
        self.copy_paint_overrides(cx, &cloned_node, paint);
        self.process_use_elements(cx, &cloned_node);

        // xml5ever declares namespaces from element names. Keeping an explicit
        // default declaration too can make the image invalid XML. Only touch
        // the paint copy, including subtrees imported by <use>. Parsed xmlns
        // and setAttribute("xmlns", ...) have different attribute namespaces.
        for node in cloned_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() {
                for namespace in [ns!(xmlns), ns!()] {
                    element.remove_attribute(cx, &namespace, &local_name!("xmlns"));
                }
            }
        }

        let xml_source: String = cloned_node
            .xml_serialize(TraversalScope::IncludeNode)
            .map_err(|_| ())?
            .into();
        // Each element evicts its own serialized image when it changes.
        // Keep identical SVGs from sharing that image cache entry.
        let xml_source = format!("<!--{}-->{xml_source}", self.uuid);
        let base64_encoded_source = base64::engine::general_purpose::STANDARD.encode(xml_source);
        let data_url = format!("data:image/svg+xml;base64,{base64_encoded_source}");
        ServoUrl::parse(&data_url)
            .map_err(|error| error!("Unable to parse serialized SVG data url: {error}"))
    }

    fn copy_paint_overrides(&self, cx: &mut JSContext, clone: &Node, paint: &SvgPaintSnapshot) {
        let mut overrides = paint.elements.iter().peekable();
        if overrides.peek().is_none() {
            return;
        }

        let original = self.upcast::<Node>().traverse_preorder(ShadowIncluding::No);
        let clones = clone.traverse_preorder(ShadowIncluding::No);
        for (original, clone) in original.zip(clones) {
            let Some(next) = overrides.peek() else {
                break;
            };
            if original.to_opaque() != next.node {
                continue;
            }
            let Some(svg) = clone.downcast::<SVGElement>() else {
                overrides.next();
                continue;
            };
            let paint_value = |paint| match paint {
                Some(SvgPaint::None) => Some("none".to_owned()),
                Some(SvgPaint::CurrentColor) => Some("currentColor".to_owned()),
                Some(SvgPaint::Color(color)) => Some(svg_color_to_css(color)),
                _ => None,
            };
            let fill = paint_value(next.fill);
            let stroke = paint_value(next.stroke);
            let stop_color = next.stop_color.map(svg_color_to_css);
            let stop_opacity = next.stop_opacity.map(|opacity| opacity.to_string());
            let mut style = String::new();
            for (name, value) in [
                ("fill", fill.as_deref()),
                ("stroke", stroke.as_deref()),
                ("stroke-width", next.width.as_deref()),
                ("stroke-dasharray", next.dash_array.as_deref()),
                ("stroke-dashoffset", next.dash_offset.as_deref()),
                ("stop-color", stop_color.as_deref()),
                ("stop-opacity", stop_opacity.as_deref()),
            ] {
                if let Some(value) = value {
                    style.push_str(&format!("{name}:{value} !important;"));
                }
            }
            let element = svg.upcast::<Element>();
            if let Some(source_style) = element.GetAttribute("style".into()) {
                style.push_str(&source_style.str());
            }
            element.set_attribute(cx, &local_name!("style"), AttrValue::String(style));
            overrides.next();
        }
    }

    fn copy_root_paint(
        cx: &mut JSContext,
        svg: &SVGElement,
        paint: SvgRootPaint,
    ) -> Result<(), ()> {
        // The detached SVG no longer inherits paint properties from the page.
        let style = svg.Style(cx);
        for (property, value) in [
            (local_name!("color"), SvgPaint::Color(paint.color)),
            (local_name!("fill"), paint.fill),
            (local_name!("stroke"), paint.stroke),
        ] {
            let css_value = match value {
                SvgPaint::None => "none".to_owned(),
                SvgPaint::Color(color) => svg_color_to_css(color),
                SvgPaint::CurrentColor => {
                    // The rasterizer expects the SVG spelling. Keep the
                    // keyword so descendants can still change their color.
                    style
                        .upcast::<crate::dom::css::cssstyledeclaration::CSSStyleDeclaration>().RemoveProperty(cx, property.to_string().into())
                        .map_err(|_| ())?;
                    svg.upcast::<Element>().set_attribute(
                        cx,
                        &property,
                        AttrValue::String("currentColor".to_owned()),
                    );
                    continue;
                },
                SvgPaint::UseSource => continue,
            };
            style
                .upcast::<crate::dom::css::cssstyledeclaration::CSSStyleDeclaration>().SetProperty(
                    cx,
                    property.to_string().into(),
                    css_value.into(),
                    "important".into(),
                )
                .map_err(|_| ())?;
        }
        Ok(())
    }

    fn process_use_elements(&self, cx: &mut JSContext, root_node: &Node) {
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() &&
                element.local_name() == &local_name!("use")
            {
                self.process_single_use_element(cx, element, root_node)
            }
        }
    }

    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        root_node: &Node,
    ) {
        let href_name = local_name!("href");
        let href = use_element.with_attribute(&ns!(), &href_name, |attr| attr.to_dom_string());
        let legacy_href =
            use_element.with_attribute(&ns!(xlink), &href_name, |attr| attr.to_dom_string());
        if let Some(legacy_href) = legacy_href {
            // Serialize the SVG 2 value once. The detached clone may contain
            // a namespaced attribute without a prefix from setAttributeNS().
            use_element.remove_attribute(cx, &ns!(xlink), &href_name);
            if href.is_none() {
                use_element.set_attribute(cx, &href_name, AttrValue::String(legacy_href.into()));
            }
        }
        let href = use_element.get_string_attribute(&href_name);
        let Some(id_string) = href.str().strip_prefix("#").map(DOMString::from) else {
            return;
        };

        let document = self.upcast::<Node>().owner_doc();
        let Some(referenced_element) = document.GetElementById(cx, id_string) else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return;
        };

        let cloned_node = Node::clone(
            cx,
            referenced_node,
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        let _ = root_node.AppendChild(cx, &cloned_node);
    }

    pub(super) fn invalidate_after_descendant_mutation(&self, no_gc: &NoGC) {
        // The first change dirties the SVG root. Further changes before serialization
        // will be captured by that redraw.
        if self.serialized_paint.borrow().is_some() && !self.needs_serialization.get() {
            self.invalidate_serialized_subtree(no_gc);
        }
    }

    fn invalidate_serialized_subtree(&self, no_gc: &NoGC) {
        self.needs_serialization.set(true);
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
    }

    fn evict_serialized_source(&self, url: &ServoUrl) {
        let owner_window = self.owner_window();
        owner_window.layout_mut().remove_cached_image(url);
        owner_window.image_cache().evict_completed_image(
            url,
            owner_window.origin().immutable(),
            &None,
        );
    }

    fn evict_serialized_subtree_and_rasterization_result(&self, no_gc: &NoGC) {
        self.owner_window()
            .image_cache()
            .evict_rasterized_image(&self.uuid);
        if let Some(Ok(url)) = self.cached_serialized_data_url.borrow_mut().take() {
            self.evict_serialized_source(&url);
        }
        *self.serialized_paint.borrow_mut() = None;
        self.invalidate_serialized_subtree(no_gc);
    }

    /// <https://www.w3.org/TR/SVG11/coords.html#ViewBoxAttribute>
    fn ratio_from_view_box(&self, view_box: &str) -> Option<f32> {
        let mut iter = view_box
            .split(|c| char_is_whitespace(c) || c == ',')
            .filter(|part| !part.is_empty());
        let _min_x = iter.next().and_then(|string| parse_double(string).ok())?;
        let _min_y = iter.next().and_then(|string| parse_double(string).ok())?;

        let width = iter.next().and_then(|string| parse_double(string).ok())?;
        if width == 0f64 {
            return None;
        }
        let height = iter.next().and_then(|string| parse_double(string).ok())?;
        if height == 0f64 {
            return None;
        }
        if width < 0f64 || height < 0f64 {
            Console::error_to_console(
                &self.global(),
                "ViewBox does not have valid dimension".into(),
            );
            return None;
        }

        if iter.next().is_none() {
            Some(width as f32 / height as f32)
        } else {
            None
        }
    }
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        let view_box_ratio = self.unsafe_get().viewbox_ratio.get();
        SVGElementData {
            source: self
                .unsafe_get()
                .cached_serialized_data_url
                .borrow()
                .clone(),
            serialized_paint: self.unsafe_get().serialized_paint.borrow().clone(),
            needs_serialization: self.unsafe_get().needs_serialization.get(),
            width,
            height,
            view_box_ratio,
            svg_id,
        }
    }
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);

        // A clone receives already parsed attributes. Update here so cloning,
        // importing and removing a viewBox all change the intrinsic ratio.
        if attr.local_name() == &local_name!("viewBox") {
            let ratio = mutation
                .new_value(attr)
                .and_then(|value| self.ratio_from_view_box(value.as_ref()));
            self.viewbox_ratio.set(ratio);
        }
        self.invalidate_serialized_subtree(cx.no_gc());
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },

            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(super_type) = self.super_type() {
            super_type.children_changed(cx, mutation);
        }

        self.invalidate_serialized_subtree(cx.no_gc());
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        self.evict_serialized_subtree_and_rasterization_result(cx.no_gc());
    }
}
