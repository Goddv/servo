/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use script::layout_dom::ServoLayoutNode;
use style::counter_style::CounterStyle;
use style::properties::longhands::list_style_type::computed_value::T as ListStyleType;
use style::values::computed::Image;
use style::values::generics::counters::Content;
use stylo_atoms::atom;

use crate::context::LayoutContext;
use crate::counters::{self, LIST_ITEM};
use crate::dom_traversal::{
    NodeAndStyleInfo, PseudoElementContentItem, generate_pseudo_element_content,
};
use crate::replaced::ReplacedContents;

/// <https://drafts.csswg.org/css-lists/#content-property>
pub(crate) fn make_marker<'dom>(
    context: &LayoutContext,
    info: &NodeAndStyleInfo<'dom>,
) -> Option<(NodeAndStyleInfo<'dom>, Vec<PseudoElementContentItem>)> {
    let marker_info =
        info.with_pseudo_element(context, style::selector_parser::PseudoElement::Marker)?;
    let style = &marker_info.style;
    let list_style = style.get_list();

    // https://drafts.csswg.org/css-lists/#marker-image
    let marker_image = || match &list_style.list_style_image {
        Image::Url(url) => Some(vec![
            PseudoElementContentItem::Replaced(ReplacedContents::from_image_url(
                marker_info.node,
                context,
                url,
            )?),
            PseudoElementContentItem::Text(" ".into()),
        ]),
        // XXX: Non-None image types unimplemented.
        Image::ImageSet(..)
        | Image::Gradient(..)
        | Image::Image(..)
        | Image::CrossFade(..)
        | Image::PaintWorklet(..)
        | Image::None => None,
        Image::LightDark(..) => unreachable!("light-dark() should be disabled"),
    };

    let content = match &marker_info.style.get_counters().content {
        Content::Items(_) => generate_pseudo_element_content(&marker_info, context),
        Content::None => return None,
        Content::Normal => marker_image().or_else(|| {
            Some(vec![PseudoElementContentItem::Text(marker_string(
                context,
                marker_info.node,
                &list_style.list_style_type,
            )?)])
        })?,
    };

    Some((marker_info, content))
}

/// <https://drafts.csswg.org/css-lists/#marker-string>
fn marker_string(
    context: &LayoutContext,
    marker: ServoLayoutNode<'_>,
    list_style_type: &ListStyleType,
) -> Option<String> {
    let suffix = match &list_style_type.0 {
        CounterStyle::None => return None,
        CounterStyle::String(string) => return Some(string.to_string()),
        CounterStyle::Name(name) => match name.0 {
            atom!("disc")
            | atom!("circle")
            | atom!("square")
            | atom!("disclosure-open")
            | atom!("disclosure-closed") => " ",
            atom!("hiragana")
            | atom!("hiragana-iroha")
            | atom!("katakana")
            | atom!("katakana-iroha")
            | atom!("cjk-decimal")
            | atom!("cjk-earthly-branch")
            | atom!("cjk-heavenly-stem")
            | atom!("japanese-informal")
            | atom!("japanese-formal")
            | atom!("simp-chinese-informal")
            | atom!("simp-chinese-formal")
            | atom!("trad-chinese-informal")
            | atom!("trad-chinese-formal")
            | atom!("cjk-ideographic") => "\u{3001}", /* "、" */
            atom!("korean-hangul-formal")
            | atom!("korean-hanja-informal")
            | atom!("korean-hanja-formal") => ", ",
            atom!("ethiopic-numeric") => "/ ",
            _ => ". ",
        },
        CounterStyle::Symbols { .. } => " ",
    };
    Some(format!(
        "{}{}",
        counters::counter(context, marker, &LIST_ITEM, &list_style_type.0),
        suffix
    ))
}
