/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The Servo adapter for the `mjw` crate. Children are atomic inline boxes or shaped tokens, and the
//! crate's algorithms place the fragments.
//! <https://w3c.github.io/mathml-core/#layout-algorithms>

use std::cell::RefCell;

use app_units::Au;
use fonts::MathFontRef;
use layout_api::{LayoutElement, LayoutNode};
use malloc_size_of::{MallocConditionalSizeOf, MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use mjw::dictionary::OperatorProperties;
use mjw::element::{Role, role};
use mjw::font::{Glyph, MathConstant, MathFont, constant_length};
use mjw::geometry::{MathBoxMetrics, MathGlyphRun, MathLayout, PlacedChild};
use mjw::layout::fraction::FractionBar;
use mjw::layout::multiscripts::Multiscripts;
use mjw::layout::padded::PaddedParameters;
use mjw::layout::radical::RadicalKind;
use mjw::layout::row::{
    RowChild, RowParent, is_operator_row, operator_properties, operator_spacing, stretched_operator,
};
use mjw::layout::script::{Script, ScriptKind};
use mjw::layout::under_over::{UnderOver, UnderOverFlags, UnderOverKind};
use mjw::layout::{ChildLayout, StretchTarget, TokenShaper};
use mjw::style::{
    font_size, fraction_rule_thickness, is_cramped, is_true, moves_limits, mspace_length,
    operator_attributes, padded_parameters,
};
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use servo_arc::Arc;
use style::Zero;
use style::computed_values::direction::T as Direction;
use style::computed_values::position::T as Position;
use style::context::SharedStyleContext;
use style::dom::NodeInfo;
use style::logical_geometry::WritingMode;
use style::properties::ComputedValues;
use style::servo::selector_parser::PseudoElement;
use style::values::computed::{BorderStyle, Color};
use style::values::specified::align::AlignFlags;
use style::values::specified::box_::Display;
use web_atoms::{local_name, ns};

use crate::cell::ArcRefCell;
use crate::containing_block::{
    ConstraintSpace, ContainingBlock, ContainingBlockSize, IndefiniteContainingBlock,
};
use crate::context::LayoutContext;
use crate::dom::{BoxSlot, LayoutBox, WeakLayoutBox};
use crate::dom_traversal::{
    BoxTreeString, Contents, NodeAndStyleInfo, NonReplacedContents, TraversalHandler,
};
use crate::flow::inline::SharedInlineStyles;
use crate::flow::inline::construct::InlineFormattingContextBuilder;
use crate::flow::{
    BlockContainer, BlockFormattingContext, BlockFormattingContextKind, BlockLevelBox,
};
use crate::formatting_contexts::{
    Baselines, IndependentFormattingContext, IndependentFormattingContextContents,
};
use crate::fragment_tree::{
    BaseFragment, BaseFragmentInfo, BoxFragment, CollapsedBlockMargins, Fragment,
    FragmentAndLogicalRect, FragmentChildren, GlyphRunFragment, PhysicalBoxSides, PositionedGlyph,
};
use crate::geom::{LogicalRect, LogicalSides, LogicalVec2, PhysicalPoint};
use crate::layout_box_base::{IndependentFormattingContextLayoutResult, LayoutBoxBase};
use crate::positioned::{
    AbsolutelyPositionedBox, PositioningContext, PositioningContextLength, StaticPositionRect,
};
use crate::sizing::{ComputeInlineContentSizes, ContentSizes, InlineContentSizesResult, LazySize};
use crate::style_ext::{ComputedValuesExt, DisplayGeneratingBox, LayoutStyle};
use crate::{PropagatedBoxTreeData, SharedStyle};

fn device_pixel(layout_context: &LayoutContext) -> Au {
    Au::from_f32_px(1.0 / layout_context.style_context.device_pixel_ratio().get())
}

fn point(inline: Au, block: Au) -> LogicalVec2<Au> {
    LogicalVec2 { inline, block }
}

fn rect(inline: Au, block: Au, size: LogicalVec2<Au>) -> LogicalRect<Au> {
    LogicalRect {
        start_corner: point(inline, block),
        size,
    }
}

#[derive(Debug)]
pub(crate) struct MathFormattingContext {
    kind: MathLayoutKind,
    /// What this element is to the row around it.
    role: Role,
    /// The parent whose row form this box's operators take.
    parent: RowParent,
    space_like: bool,
    is_math: bool,
    /// Whether this box is, or is inside, the row a table cell lays out.
    cell_content: ArcRefCell<bool>,
    children: Vec<MathChild>,
    /// The stretch the parent gives this box, which it lays itself out with. Only an under/over
    /// construct forwards it, because it is the only one the inline stretch algorithm sizes.
    pending_stretch: ArcRefCell<PendingStretch>,
}

/// The stretch constraint of a box, which reaches no heap of its own; only its cell does.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PendingStretch(Option<StretchTarget>);

impl MallocSizeOf for PendingStretch {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        0
    }
}

impl MallocSizeOf for MathFormattingContext {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.children.size_of(ops) +
            self.cell_content.size_of(ops) +
            self.pending_stretch.size_of(ops)
    }
}

#[derive(Clone, Copy, Debug)]
enum MathLayoutKind {
    Row,
    Space {
        width: Au,
        ascent: Au,
        descent: Au,
    },
    Padded(PaddedParameters),
    /// `mmultiscripts`, with the child index of its `mprescripts` element.
    Multiscripts {
        prescripts: Option<usize>,
    },
    Fraction,
    Script(ScriptKind),
    /// `msqrt` or `mroot`, with whether the root has an index.
    Radical(bool),
    UnderOver(UnderOverKind, UnderOverFlags),
}

#[derive(Debug, MallocSizeOf)]
enum MathChild {
    Box {
        box_: ArcRefCell<BlockLevelBox>,
        /// The text of an `<mo>`. Its row spaces and stretches it.
        operator: Option<String>,
        space_like: bool,
        /// An `<mtable>`, whose box is centred on the math axis.
        table: bool,
        in_flow: bool,
    },
    /// Anonymous text, laid out as a one-line inline formatting context.
    Text(BlockFormattingContext),
}

#[derive(Clone, Debug)]
struct Operator {
    text: String,
    style: Arc<ComputedValues>,
    replaces: bool,
}

// The attribute overrides are all `Copy`, so the text and the shared style are the heap sizes.
impl MallocSizeOf for Operator {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.text.size_of(ops) + self.style.conditional_size_of(ops)
    }
}

impl MathChild {
    fn in_flow(&self) -> bool {
        match self {
            MathChild::Box { in_flow, .. } => *in_flow,
            MathChild::Text(..) => true,
        }
    }

    /// Runs `f` on this child's box, when it is an independent formatting context.
    fn with_independent(&self, f: impl FnOnce(&IndependentFormattingContext)) {
        let MathChild::Box { box_, .. } = self else {
            return;
        };
        let box_ = box_.borrow();
        let BlockLevelBox::Independent(independent) = &*box_ else {
            return;
        };
        f(independent);
    }

    /// The stretch this child lays itself out with next, dropping its cached layout. The parent
    /// only knows the target once its base is laid out, so the child is laid out again and then put
    /// back, and both transitions drop the cache.
    fn set_stretch(&self, stretch: Option<StretchTarget>) {
        self.with_independent(|independent| {
            let Some(math) = independent.math() else {
                return;
            };
            let mut pending = math.pending_stretch.borrow_mut();
            if pending.0 == stretch {
                return;
            }
            pending.0 = stretch;
            independent.base.clear_fragments_and_dirty_fragment_cache();
            *independent.base.cached_inline_content_size.borrow_mut() = None;
        });
    }

    /// Marks this child as one the row of a table cell lays out. The cell centres it.
    fn mark_cell_content(&self) {
        self.with_independent(|independent| {
            if let Some(math) = independent.math() {
                *math.cell_content.borrow_mut() = true;
            }
        });
    }

    /// The fragment the queries on this child's element see.
    fn set_fragment(&self, fragment: Fragment) {
        self.with_independent(|independent| independent.base.set_fragment(fragment));
    }
}

struct LaidOutChild {
    fragments: Vec<FragmentAndLogicalRect>,
    metrics: MathBoxMetrics,
    /// What surrounds the content of the box. A stretched glyph stands inside it.
    pbm: LogicalSides<Au>,
    positioning_context: PositioningContext,
}

#[derive(Default)]
struct OperatorTree {
    nodes: Vec<mjw::operator::Node>,
    /// The node of each child of the container, in child order.
    child_nodes: Vec<usize>,
    operators: Vec<mjw::operator::Operator>,
    styles: Vec<Arc<ComputedValues>>,
}

fn push_node(tree: &mut OperatorTree, child: &MathChild) -> usize {
    let index = tree.nodes.len();
    tree.nodes.push(mjw::operator::Node {
        operator: None,
        space_like: false,
        role: Role::Token,
        construct: false,
        children: Vec::new(),
    });
    // Anonymous text is never an operator and never space-like.
    let MathChild::Box {
        box_,
        operator,
        space_like,
        ..
    } = child
    else {
        return index;
    };
    let box_ = box_.borrow();
    let BlockLevelBox::Independent(independent) = &*box_ else {
        tree.nodes[index].space_like = *space_like;
        return index;
    };
    let style = independent.base.style.clone();
    let operator = operator.as_ref().map(|text| {
        let (attributes, _) = operator_attributes(&style);
        tree.operators.push(mjw::operator::Operator {
            text: text.clone(),
            attributes,
        });
        tree.styles.push(style.clone());
        tree.operators.len() - 1
    });
    let (role, construct, space_like, children) = match independent.math() {
        Some(math) => (
            math.role,
            math.is_construct(),
            math.is_space_like(),
            math.in_flow()
                .iter()
                .map(|&child| push_node(tree, &math.children[child]))
                .collect(),
        ),
        None => (Role::Token, false, *space_like, Vec::new()),
    };
    tree.nodes[index] = mjw::operator::Node {
        operator,
        space_like,
        role,
        construct,
        children,
    };
    index
}

struct Row {
    /// The child index of each in-flow position.
    in_flow: Vec<usize>,
    operators: Vec<Option<Operator>>,
    children: Vec<RowChild>,
    properties: Vec<Option<OperatorProperties>>,
}

struct Slot {
    /// The child indices of the entry, in order.
    members: Vec<usize>,
    /// The metrics of the entry. For a group they are its row's.
    metrics: MathBoxMetrics,
    /// The row layout of the members, when there are several.
    row: Option<MathLayout>,
}

impl MathFormattingContext {
    pub(crate) fn construct(
        context: &LayoutContext,
        info: &NodeAndStyleInfo<'_>,
        contents: NonReplacedContents,
        propagated_data: PropagatedBoxTreeData,
    ) -> Self {
        let element = info.node.as_element();
        let name = element.as_ref().map(|element| element.local_name());
        let role = name.map(|name| role(name.as_ref()));
        let parent = role.map_or(RowParent::Grouping, Role::row_parent);
        let space_like = role.and_then(Role::wrapper).is_none() && is_space_like(info.node);
        let is_math = name.is_some_and(|name| *name == local_name!("math"));
        let font_size = font_size(&info.style);
        let math = info.style.get_math();
        let kind = match name.map(|name| name.as_ref()) {
            // A percentage resolves against no box, so it is as good as absent.
            // <https://w3c.github.io/mathml-core/#space-mspace>
            Some("mspace") => MathLayoutKind::Space {
                width: mspace_length(&math.math_mspace_width, font_size),
                ascent: mspace_length(&math.math_mspace_height, font_size),
                descent: mspace_length(&math.math_mspace_depth, font_size),
            },
            Some("mpadded") => MathLayoutKind::Padded(padded_parameters(&info.style)),
            Some("mfrac") => MathLayoutKind::Fraction,
            Some("msup") => MathLayoutKind::Script(ScriptKind::Superscript),
            Some("msub") => MathLayoutKind::Script(ScriptKind::Subscript),
            Some("msubsup") => MathLayoutKind::Script(ScriptKind::SubscriptSuperscript),
            Some("msqrt") => MathLayoutKind::Radical(false),
            Some("mroot") => MathLayoutKind::Radical(true),
            Some("munder") => MathLayoutKind::UnderOver(
                UnderOverKind::Under,
                UnderOverFlags {
                    accent: false,
                    accent_under: is_true(&math.math_accent_under),
                },
            ),
            Some("mover") => MathLayoutKind::UnderOver(
                UnderOverKind::Over,
                UnderOverFlags {
                    accent: is_true(&math.math_accent),
                    accent_under: false,
                },
            ),
            Some("munderover") => MathLayoutKind::UnderOver(
                UnderOverKind::UnderOver,
                UnderOverFlags {
                    accent: is_true(&math.math_accent),
                    accent_under: is_true(&math.math_accent_under),
                },
            ),
            _ => MathLayoutKind::Row,
        };
        let mut builder = MathContainerBuilder {
            context,
            propagated_data,
            children: Vec::new(),
            prescripts: None,
            multiple_prescripts: false,
        };
        // An `mspace` has no content to lay out.
        // <https://w3c.github.io/mathml-core/#space-mspace>
        if name.is_none_or(|name| *name != local_name!("mspace")) {
            contents.traverse(context, info, &mut builder);
        }
        let MathContainerBuilder {
            children,
            prescripts,
            multiple_prescripts,
            ..
        } = builder;
        // A second `mprescripts` makes the element invalid, and it lays out as an `mrow`.
        // <https://w3c.github.io/mathml-core/#prescripts-and-tensor-indices-mmultiscripts>
        let kind = match name {
            Some(name) if *name == local_name!("mmultiscripts") => {
                if multiple_prescripts {
                    MathLayoutKind::Row
                } else {
                    MathLayoutKind::Multiscripts { prescripts }
                }
            },
            _ => kind,
        };
        Self {
            kind,
            role: role.unwrap_or(Role::Grouping),
            parent,
            space_like,
            is_math,
            cell_content: ArcRefCell::new(false),
            children,
            pending_stretch: ArcRefCell::new(PendingStretch(None)),
        }
    }

    /// The contents of a MathML `<mtd>`, one anonymous `mrow` as wide as the cell.
    /// <https://w3c.github.io/mathml-core/#entry-in-table-or-matrix-mtd>
    pub(crate) fn cell(
        context: &LayoutContext,
        info: &NodeAndStyleInfo<'_>,
        contents: NonReplacedContents,
        propagated_data: PropagatedBoxTreeData,
    ) -> BlockFormattingContext {
        let mut row = Self::construct(context, info, contents, propagated_data);
        row.parent = RowParent::Grouping;
        *row.cell_content.borrow_mut() = true;
        let anonymous = info
            .with_pseudo_element(context, PseudoElement::ServoAnonymousBox)
            .unwrap_or_else(|| info.clone());
        let box_ = ArcRefCell::new(BlockLevelBox::Independent(
            IndependentFormattingContext::new(
                LayoutBoxBase::new(anonymous.node.into(), anonymous.style),
                IndependentFormattingContextContents::Math(row),
                propagated_data,
            ),
        ));
        BlockFormattingContext::from_block_container(
            BlockContainer::BlockLevelBoxes(vec![box_]),
            BlockFormattingContextKind::table_cell(),
        )
    }

    pub(crate) fn subtree_size(&self) -> usize {
        self.children
            .iter()
            .map(|child| match child {
                MathChild::Box { box_, .. } => box_.borrow().with_base(|base| base.subtree_size()),
                MathChild::Text(contents) => contents.contents.subtree_size(),
            })
            .sum()
    }

    pub(crate) fn repair_style(
        &mut self,
        context: &SharedStyleContext,
        node: &ServoLayoutNode,
        new_style: &Arc<ComputedValues>,
    ) {
        for child in &mut self.children {
            match child {
                MathChild::Box { box_, .. } => {
                    box_.borrow_mut().repair_style(context, node, new_style)
                },
                MathChild::Text(contents) => contents.repair_style(context, node, new_style),
            }
        }
    }

    /// The indices of the children that take part in the layout algorithm.
    fn in_flow(&self) -> Vec<usize> {
        self.children
            .iter()
            .enumerate()
            .filter(|(_, child)| child.in_flow())
            .map(|(index, _)| index)
            .collect()
    }

    /// Whether the row over `children` adds the operator spacing itself. A row that is an
    /// embellished operator leaves it to its parent, and an anonymous `mrow` such as the radicand
    /// of a square root is one when its own children make it one.
    /// <https://w3c.github.io/mathml-core/#layout-of-mrow>
    fn row_adds_space(&self, row: &Row) -> bool {
        !is_operator_row(&row.children)
    }

    /// Whether this box is space-like, resolved from its current children so that a tree change is
    /// seen by the next layout.
    /// <https://w3c.github.io/mathml-core/#definition-of-space-like-elements>
    fn is_space_like(&self) -> bool {
        if self.role.wrapper().is_none() {
            return self.space_like;
        }
        self.in_flow()
            .into_iter()
            .all(|index| self.child_space_like(index))
    }

    /// The space-like status of a child, from its own box where it has one.
    fn child_space_like(&self, index: usize) -> bool {
        let MathChild::Box {
            box_, space_like, ..
        } = &self.children[index]
        else {
            return false;
        };
        let box_ = box_.borrow();
        let BlockLevelBox::Independent(independent) = &*box_ else {
            return *space_like;
        };
        independent
            .math()
            .map_or(*space_like, |math| math.is_space_like())
    }

    /// Whether this element lays its children out around its first in-flow child, as a fraction, a
    /// scripted element, a limit or a multiscripts does.
    fn is_construct(&self) -> bool {
        matches!(
            self.kind,
            MathLayoutKind::Fraction |
                MathLayoutKind::Script(..) |
                MathLayoutKind::UnderOver(..) |
                MathLayoutKind::Multiscripts { .. }
        )
    }

    /// The operator tree of this container. The crate walks it to find the core operator of a
    /// child.
    fn operator_tree(&self) -> OperatorTree {
        let mut tree = OperatorTree::default();
        tree.nodes.push(mjw::operator::Node {
            operator: None,
            space_like: self.space_like,
            role: self.role,
            construct: self.is_construct(),
            children: Vec::new(),
        });
        for child in &self.children {
            let node = push_node(&mut tree, child);
            tree.child_nodes.push(node);
        }
        tree.nodes[0].children = self
            .in_flow()
            .into_iter()
            .map(|index| tree.child_nodes[index])
            .collect();
        tree
    }

    /// The operator a child reduces to, with the style its attributes and font are read from.
    fn child_operator(&self, tree: &OperatorTree, index: usize) -> Option<Operator> {
        self.core_operator(tree, *tree.child_nodes.get(index)?)
    }

    /// The operator the node at `node` reduces to.
    fn core_operator(&self, tree: &OperatorTree, node: usize) -> Option<Operator> {
        let core = mjw::operator::core_operator(&tree.nodes, &tree.operators, node)?;
        let data = tree.operators.get(core.operator)?;
        let style = tree.styles.get(core.operator)?;
        Some(Operator {
            text: data.text.clone(),
            style: style.clone(),
            replaces: core.replaces,
        })
    }

    /// The glyph of a scripted element's base, when it is a single-character `<mo>`. The correction
    /// belongs to the glyph.
    /// TODO: use the correction a child reports for an `<mi>` or `<mn>` base. It keeps zero today.
    /// <https://w3c.github.io/mathml-core/#base-with-subscript>
    fn base_glyph(&self, in_flow: &[usize], font: &MathFontRef) -> Option<Glyph> {
        let index = *in_flow.first()?;
        let MathChild::Box { operator, .. } = &self.children[index] else {
            return None;
        };
        let mut characters = operator.as_ref()?.chars();
        let character = characters.next()?;
        if characters.next().is_some() {
            return None;
        }
        font.glyph(character)
    }

    /// The row of `parent` over the children at `members`.
    fn row_of(&self, parent: RowParent, in_flow: &[usize]) -> Row {
        let tree = self.operator_tree();
        self.row_with(parent, in_flow, &tree)
    }

    /// The row of `parent` over `in_flow`, read off the operator tree the caller built.
    fn row_with(&self, parent: RowParent, in_flow: &[usize], tree: &OperatorTree) -> Row {
        let in_flow = in_flow.to_vec();
        let operators: Vec<Option<Operator>> = in_flow
            .iter()
            .map(|&index| self.child_operator(tree, index))
            .collect();
        let children: Vec<RowChild> = in_flow
            .iter()
            .enumerate()
            .map(|(position, &index)| match &operators[position] {
                Some(operator) => {
                    let (attributes, font_size) = operator_attributes(&operator.style);
                    RowChild::Operator {
                        text: operator.text.clone(),
                        attributes,
                        font_size,
                    }
                },
                None => RowChild::Box {
                    space_like: tree.nodes[tree.child_nodes[index]].space_like,
                },
            })
            .collect();
        let properties = operator_properties(parent, &children);
        Row {
            in_flow,
            operators,
            children,
            properties,
        }
    }

    /// Lays out the children at `members` as the anonymous `mrow` a construct wraps them in.
    /// <https://w3c.github.io/mathml-core/#anonymous-mrow-boxes>
    fn group(
        &self,
        ctx: Ctx<'_>,
        members: &[usize],
        laid_out: &RefCell<Vec<LaidOutChild>>,
    ) -> Slot {
        let metrics: Vec<MathBoxMetrics> = members
            .iter()
            .map(|&index| laid_out.borrow()[index].metrics)
            .collect();
        let row = self.row_of(self.parent, members);
        let metrics = Metrics {
            row: &row,
            in_flow: members,
            metrics: &metrics,
            pbm: None,
            // TODO: a member of a group is never stretched by the group's row, because this
            // adapter passes no font here, so a stretched operator inside a group keeps its size.
            font: None,
            context: None,
            relayout: None,
        };
        let construct = mjw::layout::Construct::Row {
            parent: RowParent::Grouping,
            add_space: self.row_adds_space(&row),
            children: &row.children,
        };
        let layout = mjw::layout::layout(ctx.style, ctx.font, construct, &metrics);
        Slot {
            members: members.to_vec(),
            metrics: layout.metrics,
            row: Some(layout),
        }
    }

    /// Whether the children this box has fit its own algorithm, and not an `mrow`.
    fn fits(&self, child_count: usize, has_scripts: bool) -> bool {
        match self.kind {
            MathLayoutKind::Fraction => child_count == 2,
            // A square root always applies to an anonymous `mrow` base, even when it is empty.
            // <https://w3c.github.io/mathml-core/#radicals-msqrt-mroot>
            MathLayoutKind::Script(kind) => child_count == kind.children(),
            MathLayoutKind::Radical(index) => !index || child_count == 2,
            MathLayoutKind::UnderOver(kind, _) => child_count == kind.children(),
            MathLayoutKind::Multiscripts { .. } => has_scripts,
            MathLayoutKind::Row | MathLayoutKind::Space { .. } | MathLayoutKind::Padded(..) => true,
        }
    }

    /// The algorithm that lays this box out, the element's own unless its children do not fit it,
    /// and then an `mrow`.
    fn algorithm(
        &self,
        style: &ComputedValues,
        row_children: &[RowChild],
        child_count: usize,
        has_scripts: bool,
    ) -> MathLayoutKind {
        if !self.fits(child_count, has_scripts) {
            return MathLayoutKind::Row;
        }
        // In compact style a `movablelimits` base gets its scripts beside it, like `msub` does.
        // <https://w3c.github.io/mathml-core/#underscripts-and-overscripts-munder-mover-munderover>
        match self.kind {
            MathLayoutKind::UnderOver(kind, _)
                if moves_limits(style, self.parent, row_children) =>
            {
                MathLayoutKind::Script(match kind {
                    UnderOverKind::Under => ScriptKind::Subscript,
                    UnderOverKind::Over => ScriptKind::Superscript,
                    UnderOverKind::UnderOver => ScriptKind::SubscriptSuperscript,
                })
            },
            kind => kind,
        }
    }

    /// The crate construct of `kind` over the children this box has.
    fn crate_construct<'a>(
        &self,
        ctx: Ctx<'_>,
        kind: MathLayoutKind,
        scripts: Option<Multiscripts>,
        stretch: Option<StretchTarget>,
        children: &'a Metrics<'a>,
        add_space: bool,
    ) -> mjw::layout::Construct<'a> {
        use mjw::layout::Construct;
        let device_pixel = ctx.device_pixel;
        match kind {
            MathLayoutKind::Row => Construct::Row {
                parent: self.parent,
                add_space,
                children: &children.row.children,
            },
            MathLayoutKind::Space {
                width,
                ascent,
                descent,
            } => Construct::Space {
                width,
                ascent,
                descent,
            },
            MathLayoutKind::Padded(parameters) => Construct::Padded(parameters),
            MathLayoutKind::Multiscripts { .. } => match scripts {
                Some(scripts) => Construct::Multiscripts(scripts),
                None => Construct::Row {
                    parent: self.parent,
                    add_space,
                    children: &children.row.children,
                },
            },
            MathLayoutKind::Fraction => Construct::Fraction(FractionBar {
                thickness: fraction_rule_thickness(ctx.style, ctx.font),
                device_pixel,
            }),
            MathLayoutKind::Script(kind) => Construct::Script(Script {
                // The base's own properties decide whether it grows to the display size.
                properties: &children.row.properties,
                kind,
                base_glyph: self.base_glyph(children.in_flow, ctx.font),
                cramped: is_cramped(ctx.style),
            }),
            MathLayoutKind::Radical(index) => Construct::Radical {
                kind: if index {
                    RadicalKind::Root
                } else {
                    RadicalKind::SquareRoot
                },
                device_pixel,
            },
            MathLayoutKind::UnderOver(kind, flags) => Construct::UnderOver(UnderOver {
                kind,
                properties: &children.row.properties,
                flags,
                stretch,
            }),
        }
    }

    pub(crate) fn layout(
        &self,
        layout_context: &LayoutContext,
        positioning_context: &mut PositioningContext,
        containing_block: &ContainingBlock,
        _lazy_block_size: &LazySize,
        base: &LayoutBoxBase,
    ) -> IndependentFormattingContextLayoutResult {
        // The math axis is what an `<mtable>` centres its box on, so a child is laid out knowing it.
        let math_font = MathFontRef::new(
            &layout_context.font_context,
            layout_context.painter_id,
            &base.style,
        );
        let ctx = Ctx {
            style: &base.style,
            font: &math_font,
            device_pixel: device_pixel(layout_context),
        };
        let axis = constant_length(ctx.font, MathConstant::AxisHeight);
        if *self.cell_content.borrow() {
            self.children.iter().for_each(MathChild::mark_cell_content);
        }
        // Every child is laid out once up front, because a construct lays some of them out again
        // once it knows the width its base covers.
        let laid_out = RefCell::new(
            self.children
                .iter()
                .map(|child| layout_child(child, layout_context, containing_block, axis))
                .collect::<Vec<_>>(),
        );
        let tree = self.operator_tree();
        let row = self.row_with(self.parent, &self.in_flow(), &tree);
        // The row of an element adds the spacing unless the element itself is an embellished
        // operator, which is a different question from the one `row_adds_space` answers.
        let add_space = self.is_math || self.core_operator(&tree, 0).is_none();
        let scripts = self.scripts();
        let kind = self.algorithm(
            &base.style,
            &row.children,
            row.in_flow.len(),
            scripts.is_some(),
        );
        let slots = self.slots(kind, ctx, &row.in_flow, &laid_out);
        let metrics: Vec<MathBoxMetrics> = slots.iter().map(|slot| slot.metrics).collect();
        let pbm: Vec<LogicalSides<Au>> = row
            .in_flow
            .iter()
            .map(|&index| laid_out.borrow()[index].pbm)
            .collect();
        let children = Metrics {
            row: &row,
            in_flow: &row.in_flow,
            metrics: &metrics,
            pbm: Some(&pbm),
            // TODO: an RTL operator needs the mirrored glyph, which the crate cannot ask the font
            // for yet, when it can.
            font: (base.style.get_inherited_box().direction == Direction::Ltr)
                .then_some(&math_font),
            context: Some(layout_context),
            relayout: Some(Relayout {
                children: &self.children,
                in_flow: &row.in_flow,
                laid_out: &laid_out,
                context: layout_context,
                containing_block,
                axis,
            }),
        };
        // The constraint the box this construct sits in gives it, which it passes to its base. It
        // stays set: the parent replaces it when it has another one, and clears the cache with it.
        let stretch = self.pending_stretch.borrow().0;
        let construct = self.crate_construct(ctx, kind, scripts, stretch, &children, add_space);
        let mut layout = mjw::layout::layout(ctx.style, ctx.font, construct, &children);
        self.place_prescripts(&mut layout, kind, &row.in_flow);

        let ascent = layout.metrics.ascent;
        let placement = Placement {
            centering: self.centering_offset(containing_block, layout.metrics.inline_size),
            ascent,
            containing_block,
        };
        let painting = Painting {
            style: &base.style,
            font: &math_font,
            context: layout_context,
            placement,
        };
        let mut layout = self.box_layout(layout, slots, &laid_out, placement, tree);
        let fragments = layout.fragments(&painting, positioning_context);
        let content_block_size = layout.layout.metrics.ascent + layout.layout.metrics.descent;

        IndependentFormattingContextLayoutResult {
            fragments: FragmentChildren(fragments),
            content_block_size,
            collapsible_margins_in_children: CollapsedBlockMargins::zero(),
            content_inline_size_for_table: None,
            baselines: Baselines {
                first: Some(ascent),
                last: Some(ascent),
            },
            depends_on_block_constraints: false,
            specific_layout_info: None,
        }
    }

    /// The scripts an `mmultiscripts` splits its in-flow children into, read fresh because a DOM
    /// change moves the split.
    fn scripts(&self) -> Option<Multiscripts> {
        match self.kind {
            MathLayoutKind::Multiscripts { prescripts } => multiscripts(&self.children, prescripts),
            _ => None,
        }
    }

    /// One slot per child of the algorithm, where a square root or an `mpadded` wraps all of its
    /// children in one anonymous `mrow`.
    fn slots(
        &self,
        kind: MathLayoutKind,
        ctx: Ctx<'_>,
        in_flow: &[usize],
        laid_out: &RefCell<Vec<LaidOutChild>>,
    ) -> Vec<Slot> {
        let single = |&index: &usize| Slot {
            members: vec![index],
            metrics: laid_out.borrow()[index].metrics,
            row: None,
        };
        match kind {
            // <https://w3c.github.io/mathml-core/#anonymous-mrow-boxes>
            MathLayoutKind::Radical(false) if in_flow.len() != 1 => {
                vec![self.group(ctx, in_flow, laid_out)]
            },
            // The anonymous row of an `mpadded` is its single child, even when it is empty.
            // <https://w3c.github.io/mathml-core/#inner-box-and-requested-parameters>
            MathLayoutKind::Padded(..) if in_flow.is_empty() => vec![Slot {
                members: Vec::new(),
                metrics: MathBoxMetrics::zero(),
                row: None,
            }],
            MathLayoutKind::Padded(..) => vec![self.group(ctx, in_flow, laid_out)],
            _ => in_flow.iter().map(single).collect(),
        }
    }

    /// How far a centred construct moves its content on the inline axis.
    /// <https://w3c.github.io/mathml-core/#the-top-level-math-element>
    fn centering_offset(&self, containing_block: &ContainingBlock, inline_size: Au) -> Au {
        let centres = matches!(
            self.kind,
            MathLayoutKind::Fraction | MathLayoutKind::UnderOver(..)
        );
        if !self.is_math && !centres && !*self.cell_content.borrow() {
            return Au::zero();
        }
        let offset = mjw::layout::centering_offset(containing_block.inline_size(), inline_size);
        // Content wider than its box overflows on both sides, except in a row.
        // <https://w3c.github.io/mathml-core/#table-or-matrix-mtable>
        if *self.cell_content.borrow() || centres {
            offset
        } else {
            offset.max(Au::zero())
        }
    }

    /// Places the `mprescripts` box of an `mmultiscripts` with its base.
    /// <https://w3c.github.io/mathml-core/#prescripts-and-tensor-indices-mmultiscripts>
    fn place_prescripts(&self, layout: &mut MathLayout, kind: MathLayoutKind, in_flow: &[usize]) {
        let MathLayoutKind::Multiscripts {
            prescripts: Some(prescripts),
        } = kind
        else {
            return;
        };
        let (Some(base), Some(position)) = (
            layout.children.iter().find(|child| child.index == 0),
            in_flow.iter().position(|&child| child == prescripts),
        ) else {
            return;
        };
        layout.children.push(PlacedChild {
            index: position,
            offset: base.offset,
        });
    }

    /// The layout of this box, with the children it placed and the slots they came from.
    fn box_layout<'a>(
        &'a self,
        layout: MathLayout,
        slots: Vec<Slot>,
        laid_out: &RefCell<Vec<LaidOutChild>>,
        placement: Placement<'a>,
        tree: OperatorTree,
    ) -> BoxLayout<'a> {
        BoxLayout {
            container: self,
            layout,
            run_rects: Vec::new(),
            slots,
            laid_out: std::mem::take(&mut *laid_out.borrow_mut()),
            placement,
            tree,
        }
    }

    pub(crate) fn layout_style<'a>(&self, base: &'a LayoutBoxBase) -> LayoutStyle<'a> {
        LayoutStyle::Default(&base.style)
    }

    pub(crate) fn attached_to_tree(&self, layout_box: WeakLayoutBox) {
        for child in &self.children {
            match child {
                MathChild::Box { box_, .. } => {
                    box_.borrow_mut().with_base_mut(|base| {
                        base.parent_box.replace(layout_box.clone());
                    });
                },
                MathChild::Text(contents) => contents.attached_to_tree(layout_box.clone()),
            }
        }
    }
}

impl ComputeInlineContentSizes for MathFormattingContext {
    fn compute_inline_content_sizes(
        &self,
        layout_context: &LayoutContext,
        constraint_space: &ConstraintSpace,
    ) -> InlineContentSizesResult {
        let tree = self.operator_tree();
        let row = self.row_with(self.parent, &self.in_flow(), &tree);
        let adds_space = self.is_math || self.core_operator(&tree, 0).is_none();
        let containing_block: IndefiniteContainingBlock = constraint_space.into();
        // Each in-flow child at its own max-content size, which is what the crate needs to decide
        // the inline size of the math content.
        let mut content_size = Au::zero();
        let mut depends_on_block_constraints = false;
        let mut pbm: Vec<LogicalSides<Au>> = vec![LogicalSides::zero(); row.in_flow.len()];
        let mut child_metrics = Vec::with_capacity(row.in_flow.len());
        for (position, &index) in row.in_flow.iter().enumerate() {
            let child = child_content_size(
                &self.children[index],
                layout_context,
                constraint_space,
                &containing_block,
            );
            let size = child.map_or(Au::zero(), |child| child.inline_size);
            depends_on_block_constraints |=
                child.is_some_and(|child| child.depends_on_block_constraints);
            content_size += size;
            child_metrics.push(MathBoxMetrics {
                inline_size: size,
                ..MathBoxMetrics::zero()
            });
            // The spacing is a fraction of the operator's own font size, under the same rule as in
            // the layout path, or the box reports a width it does not paint.
            if let RowChild::Operator {
                attributes,
                font_size,
                ..
            } = row.children[position] &&
                adds_space
            {
                let (left, right) =
                    operator_spacing(font_size, row.properties[position], attributes);
                content_size += left + right;
            }
        }
        // A stretched operator reaches the tallest sibling, so the row needs block metrics that the
        // content sizes do not carry. Only worth laying out where an operator stretches.
        let stretches = row.children.iter().enumerate().any(|(position, child)| {
            matches!(child, RowChild::Operator { .. }) &&
                row.properties[position].is_some_and(|properties| {
                    properties.large_op ||
                        (properties.stretchy &&
                            properties.stretch_axis == mjw::dictionary::Axis::Block)
                })
        });
        // Laying a child out here needs a containing block the intrinsic pass does not have, so it
        // is only done when no child reads it. A percentage or aspect-ratio child keeps the sum.
        if stretches && !child_metrics.is_empty() && !depends_on_block_constraints {
            let font = MathFontRef::new(
                &layout_context.font_context,
                layout_context.painter_id,
                constraint_space.style,
            );
            let axis = constant_length(&font, MathConstant::AxisHeight);
            let containing_block = ContainingBlock {
                size: ContainingBlockSize::new(
                    content_size,
                    constraint_space.maybe_quirky_block_size,
                ),
                style: constraint_space.style,
            };
            for (position, &index) in row.in_flow.iter().enumerate() {
                let child = layout_child(
                    &self.children[index],
                    layout_context,
                    &containing_block,
                    axis,
                );
                child_metrics[position] = child.metrics;
                pbm[position] = child.pbm;
            }
        }
        // A square root or an `mpadded` wraps several children in one anonymous row, and the crate
        // reads one child for it, so the intrinsic size is the row's.
        let kind = self.algorithm(
            constraint_space.style,
            &row.children,
            child_metrics.len(),
            self.scripts().is_some(),
        );
        let grouped = match kind {
            MathLayoutKind::Radical(false) if child_metrics.len() != 1 => true,
            MathLayoutKind::Padded(..) => true,
            _ => false,
        };
        if grouped {
            let font = MathFontRef::new(
                &layout_context.font_context,
                layout_context.painter_id,
                constraint_space.style,
            );
            let ctx = Ctx {
                style: constraint_space.style,
                font: &font,
                device_pixel: device_pixel(layout_context),
            };
            let members = self.row_of(RowParent::Grouping, &row.in_flow);
            let children = Metrics {
                row: &members,
                in_flow: &members.in_flow,
                metrics: &child_metrics,
                pbm: Some(&pbm),
                font: None,
                context: None,
                relayout: None,
            };
            let construct = mjw::layout::Construct::Row {
                parent: RowParent::Grouping,
                add_space: self.row_adds_space(&members),
                children: &members.children,
            };
            let group = mjw::layout::layout(ctx.style, ctx.font, construct, &children);
            child_metrics = vec![group.metrics];
        }
        let content_size = match self.kind {
            // An `mspace` is as wide as its `width` attribute, and an `mpadded` as wide as its
            // requested width.
            MathLayoutKind::Space { width, .. } => width.max(Au::zero()),
            MathLayoutKind::Padded(parameters) => parameters.width.resolve(content_size),
            _ => {
                // An element whose children do not fit its algorithm lays out as a row, and the
                // sum of its children's sizes is the width there is.
                let scripts = self.scripts();
                if !self.fits(child_metrics.len(), scripts.is_some()) {
                    return InlineContentSizesResult {
                        sizes: ContentSizes {
                            min_content: content_size,
                            max_content: content_size,
                        },
                        depends_on_block_constraints,
                    };
                }
                let font = MathFontRef::new(
                    &layout_context.font_context,
                    layout_context.painter_id,
                    constraint_space.style,
                );
                let kind = self.algorithm(
                    constraint_space.style,
                    &row.children,
                    child_metrics.len(),
                    scripts.is_some(),
                );
                let children = Metrics {
                    row: &row,
                    in_flow: &row.in_flow,
                    metrics: &child_metrics,
                    pbm: Some(&pbm),
                    // The inline stretch comes from the parent, so the intrinsic size counts a
                    // glyph at the size the font shapes it.
                    font: Some(&font),
                    context: Some(layout_context),
                    relayout: None,
                };
                // A construct stretched along the inline axis is as wide as its constraint.
                // <https://w3c.github.io/mathml-core/#algorithm-for-stretching-operators-along-the-inline-axis>
                let ctx = Ctx {
                    style: constraint_space.style,
                    font: &font,
                    device_pixel: device_pixel(layout_context),
                };
                let stretch = self.pending_stretch.borrow().0;
                let construct =
                    self.crate_construct(ctx, kind, scripts, stretch, &children, adds_space);
                mjw::layout::layout(ctx.style, ctx.font, construct, &children)
                    .metrics
                    .inline_size
            },
        };
        InlineContentSizesResult {
            sizes: ContentSizes {
                min_content: content_size,
                max_content: content_size,
            },
            depends_on_block_constraints,
        }
    }
}

#[derive(Clone, Copy)]
struct ChildSizes {
    inline_size: Au,
    depends_on_block_constraints: bool,
}

fn child_content_size(
    child: &MathChild,
    layout_context: &LayoutContext,
    constraint_space: &ConstraintSpace,
    containing_block: &IndefiniteContainingBlock,
) -> Option<ChildSizes> {
    let sizes = match child {
        MathChild::Box { box_, .. } => match &*box_.borrow() {
            BlockLevelBox::Independent(independent) => independent.outer_inline_content_sizes(
                layout_context,
                containing_block,
                &LogicalVec2::zero(),
                false, /* auto_block_size_stretches_to_containing_block */
                false, /* skippable_for_block_percentage_quirk */
            ),
            _ => return None,
        },
        MathChild::Text(contents) => {
            contents.compute_inline_content_sizes(layout_context, constraint_space)
        },
    };
    Some(ChildSizes {
        inline_size: sizes.sizes.max_content.max(sizes.sizes.min_content),
        depends_on_block_constraints: sizes.depends_on_block_constraints,
    })
}

/// The scripts of an `mmultiscripts`, or `None` when it is invalid and lays out as an `mrow`.
/// Positions in the in-flow child list, which is how the crate names a child layout.
/// <https://w3c.github.io/mathml-core/#prescripts-and-tensor-indices-mmultiscripts>
fn multiscripts(children: &[MathChild], prescripts: Option<usize>) -> Option<Multiscripts> {
    let in_flow: Vec<usize> = children
        .iter()
        .enumerate()
        .filter(|(_, child)| child.in_flow())
        .map(|(index, _)| index)
        .collect();
    let prescripts = match prescripts {
        Some(index) => Some(in_flow.iter().position(|&child| child == index)?),
        None => None,
    };
    // The base comes first, then an even number of postscripts, then the `mprescripts` element
    // and an even number of prescripts.
    let postscripts_end = prescripts.unwrap_or(in_flow.len());
    let postscripts = postscripts_end.checked_sub(1)?;
    let pre_start = prescripts.map_or(in_flow.len(), |position| position + 1);
    let prescripts = in_flow.len() - pre_start;
    if !postscripts.is_multiple_of(2) || !prescripts.is_multiple_of(2) {
        return None;
    }
    // The pairs are the in-flow children two by two, in document order, on each side of the base.
    let pairs = |start: usize, count: usize| {
        (0..count / 2)
            .map(|pair| (start + 2 * pair, start + 2 * pair + 1))
            .collect()
    };
    Some(Multiscripts {
        postscripts: pairs(1, postscripts),
        prescripts: pairs(pre_start, prescripts),
    })
}

fn layout_child(
    child: &MathChild,
    layout_context: &LayoutContext,
    containing_block: &ContainingBlock,
    axis: Au,
) -> LaidOutChild {
    match child {
        MathChild::Box { box_, table, .. } => {
            box_child(box_, *table, layout_context, containing_block, axis)
        },
        MathChild::Text(contents) => text_child(contents, layout_context, containing_block),
    }
}

fn box_child(
    box_: &ArcRefCell<BlockLevelBox>,
    table: bool,
    layout_context: &LayoutContext,
    containing_block: &ContainingBlock,
    axis: Au,
) -> LaidOutChild {
    let box_ = box_.borrow();
    let mut positioning_context = PositioningContext::default();
    // An absolutely positioned child takes no part in the math layout. Its box is hoisted for an
    // ancestor to lay out, and the placeholder stays here for paint order.
    if let BlockLevelBox::OutOfFlowAbsolutelyPositionedBox(absolute) = &*box_ {
        let hoisted = AbsolutelyPositionedBox::to_hoisted(
            absolute.clone(),
            StaticPositionRect::default(),
            LogicalVec2 {
                inline: AlignFlags::START,
                block: AlignFlags::START,
            },
            containing_block.style.writing_mode,
        );
        let placeholder = Fragment::AbsoluteOrFixedPositionedPlaceholder(hoisted.fragment.clone());
        positioning_context.push(hoisted);
        return LaidOutChild {
            fragments: vec![FragmentAndLogicalRect::new(
                placeholder,
                LogicalRect::zero(),
            )],
            metrics: MathBoxMetrics::zero(),
            pbm: LogicalSides::zero(),
            positioning_context,
        };
    }
    let BlockLevelBox::Independent(independent) = &*box_ else {
        // A box the builder did not wrap as independent has nothing to lay out here.
        return LaidOutChild {
            fragments: Vec::new(),
            metrics: MathBoxMetrics::zero(),
            pbm: LogicalSides::zero(),
            positioning_context,
        };
    };
    let result = independent.layout_float_or_atomic_inline(
        layout_context,
        &mut positioning_context,
        containing_block,
    );
    let content_size = result.fragment.logical_rect.size;
    let size = result.pbm_sums.sum() + content_size;
    let ascent = result
        .baselines
        .first
        .or(result.baselines.last)
        .map_or(size.block, |baseline| {
            result.pbm_sums.block_start + baseline
        });
    let descent = size.block - ascent;
    // The box keeps its line metrics, which padding and border are measured against.
    // <https://w3c.github.io/mathml-core/#box-model>
    // TODO: a box with no glyph ink reports its box. Painted ink other than glyphs could say better.
    let (mut ink_ascent, mut ink_descent) = ink_extent(
        &result.fragment.fragment.children,
        result.pbm_sums.block_start,
        ascent,
    )
    .unwrap_or((ascent, descent));
    // The centre of a table is aligned with the math axis.
    // <https://w3c.github.io/mathml-core/#table-or-matrix-mtable>
    let mut ascent = ascent;
    let mut descent = descent;
    if table {
        let centred = size.block / 2 + axis;
        let shift = centred - ascent;
        ascent = centred;
        descent = size.block - centred;
        ink_ascent += shift;
        ink_descent -= shift;
    }
    let fragment = Fragment::Box(std::sync::Arc::new(result.fragment.fragment));
    independent.base.set_fragment(fragment.clone());
    let rect = rect(
        result.pbm_sums.inline_start,
        result.pbm_sums.block_start,
        content_size,
    );
    LaidOutChild {
        fragments: vec![FragmentAndLogicalRect::new(fragment, rect)],
        metrics: MathBoxMetrics {
            inline_size: size.inline,
            ascent,
            descent,
            ink_ascent,
            ink_descent,
            italic_correction: Au::zero(),
            top_accent_attachment: None,
        },
        pbm: result.pbm_sums,
        positioning_context,
    }
}

fn text_child(
    contents: &BlockFormattingContext,
    layout_context: &LayoutContext,
    containing_block: &ContainingBlock,
) -> LaidOutChild {
    // Anonymous text is one atom of the row, so it is as wide as its own content, not as wide as
    // the containing block the math box was laid out in.
    let sizes = contents.compute_inline_content_sizes(
        layout_context,
        &ConstraintSpace::new(
            containing_block.size.maybe_quirky_block_size,
            containing_block.style,
            None,
        ),
    );
    let containing_block = &ContainingBlock {
        size: ContainingBlockSize {
            inline_size: sizes.sizes.max_content,
            ..containing_block.size.clone()
        },
        style: containing_block.style,
    };
    let mut positioning_context = PositioningContext::default();
    let result = contents.layout(
        layout_context,
        &mut positioning_context,
        containing_block,
        &LazySize::intrinsic(),
        None,
    );
    let ascent = result
        .baselines
        .first
        .or(result.baselines.last)
        .unwrap_or(result.content_block_size);
    let descent = result.content_block_size - ascent;
    let inline_size = result
        .fragments
        .0
        .iter()
        .map(|fragment| {
            fragment.logical_rect.start_corner.inline + fragment.logical_rect.size.inline
        })
        .max()
        .unwrap_or(Au::zero());
    let mut top = None;
    let mut bottom = None;
    let mut baseline = None;
    for fragment in &result.fragments.0 {
        fragments_ink(
            &fragment.fragment,
            fragment.logical_rect.start_corner.block,
            &mut top,
            &mut bottom,
            &mut baseline,
        );
    }
    // TODO: the same for a line: the box extent stands in until painted ink can be measured.
    // The ascent is measured to the baseline the glyphs paint from, which half-leading can put
    // below the line's own baseline, so that a box hugging the ink holds it.
    let ink = top
        .zip(bottom)
        .zip(baseline)
        .map(|((top, bottom), baseline)| (baseline - top, bottom - baseline));
    let (ink_ascent, ink_descent) = ink.unwrap_or((ascent, descent));
    let mut fragments = result.fragments.0;
    // A math box is an ink box, so the leading above the ink is not part of it.
    // <https://w3c.github.io/mathml-core/#box-model>
    if ink.is_some() {
        let shift = ink_ascent - ascent;
        for fragment in &mut fragments {
            fragment.logical_rect.start_corner.block += shift;
        }
    }
    LaidOutChild {
        fragments,
        metrics: MathBoxMetrics {
            inline_size,
            ascent: ink_ascent,
            descent: ink_descent,
            ink_ascent,
            ink_descent,
            italic_correction: Au::zero(),
            top_accent_attachment: None,
        },
        pbm: LogicalSides::zero(),
        positioning_context,
    }
}

fn ink_extent(children: &[Fragment], origin: Au, baseline: Au) -> Option<(Au, Au)> {
    let mut top: Option<Au> = None;
    let mut bottom: Option<Au> = None;
    for child in children {
        fragments_ink(child, origin, &mut top, &mut bottom, &mut None);
    }
    Some((baseline - top?, bottom? - baseline))
}

fn glyph_ink(
    font: &fonts::FontRef,
    glyph: fonts::skrifa::GlyphId,
    baseline: Au,
    offset: f32,
) -> Option<(Au, Au)> {
    let units_per_em = font.skrifa_font().units_per_em() as f32;
    if units_per_em == 0.0 {
        return None;
    }
    let scale = font.horizontal_metrics().em_size.to_f32_px() / units_per_em;
    let extents = font.skrifa_font().glyph_metrics().extents(glyph)?;
    let top = baseline - Au::from_f32_px(extents.y_bearing * scale - offset);
    let bottom = baseline + Au::from_f32_px((extents.height - extents.y_bearing) * scale + offset);
    Some((top, bottom))
}

/// Collects the top and bottom of what a subtree paints, measured down from `origin`, and the
/// baseline the glyphs are painted from, which the line's own ascent need not place.
/// TODO: this walks physical block coordinates, so ink is measured in the wrong axis for vertical writing modes, when math layout supports them.
fn fragments_ink(
    fragment: &Fragment,
    origin: Au,
    top: &mut Option<Au>,
    bottom: &mut Option<Au>,
    painted_baseline: &mut Option<Au>,
) {
    let mut include = |top_edge: Au, bottom_edge: Au| {
        *top = Some(top.map_or(top_edge, |top| top.min(top_edge)));
        *bottom = Some(bottom.map_or(bottom_edge, |bottom| bottom.max(bottom_edge)));
    };
    match fragment {
        Fragment::Text(text) => {
            let baseline = origin + text.font.horizontal_metrics().ascent;
            painted_baseline.get_or_insert(baseline);
            if let Some(shaped_text_slice) = &text.shaped_text_slice {
                for glyph in shaped_text_slice.glyphs() {
                    // A glyph offset moves its ink along the block axis.
                    let offset = glyph.offset().map_or(0.0, |offset| offset.y.to_f32_px());
                    let id = fonts::skrifa::GlyphId::new(glyph.id());
                    if let Some(ink) = glyph_ink(&text.font, id, baseline, offset) {
                        include(ink.0, ink.1);
                    }
                }
            }
        },
        Fragment::GlyphRun(run) => {
            for glyph in &run.glyphs {
                // The point is the pen position of the glyph, in physical coordinates from the
                // top left of the run.
                let baseline = origin + glyph.point.y;
                painted_baseline.get_or_insert(baseline);
                let id = fonts::skrifa::GlyphId::new(glyph.glyph);
                if let Some(ink) = glyph_ink(&run.font, id, baseline, 0.0) {
                    include(ink.0, ink.1);
                }
            }
        },
        // A box with no children still paints its own background and border.
        Fragment::Box(box_) | Fragment::Float(box_) => {
            let top_edge = origin + box_.base.rect().origin.y;
            if box_.children.is_empty() {
                include(top_edge, top_edge + box_.base.rect().size.height);
                return;
            }
            for child in &box_.children {
                fragments_ink(child, top_edge, top, bottom, painted_baseline);
            }
        },
        Fragment::Positioning(positioning) => {
            let origin = origin + positioning.base.rect().origin.y;
            for child in &positioning.children {
                fragments_ink(child, origin, top, bottom, painted_baseline);
            }
        },
        _ => {},
    }
}

fn place_child(
    fragments: &mut Vec<FragmentAndLogicalRect>,
    child: &mut LaidOutChild,
    inline_offset: Au,
    baseline: Au,
    stretched: Option<LogicalRect<Au>>,
    containing_block: &ContainingBlock,
    positioning_context: &mut PositioningContext,
) {
    let writing_mode = containing_block.style.writing_mode;
    for fragment in &mut child.fragments {
        let mut fragment = fragment.clone();
        if let (Some(rect), Fragment::Box(box_)) = (stretched, &fragment.fragment) {
            fragment.fragment = stretched_box(box_, rect.size, writing_mode);
            fragment.logical_rect = rect;
            fragments.push(fragment);
            continue;
        }
        fragment.logical_rect.start_corner.inline += inline_offset;
        fragment.logical_rect.start_corner.block += baseline - child.metrics.ascent;
        fragments.push(fragment);
    }
    place_hoisted_fragments(
        child,
        inline_offset,
        baseline,
        containing_block,
        positioning_context,
    );
}

fn stretched_box(box_: &BoxFragment, size: LogicalVec2<Au>, writing_mode: WritingMode) -> Fragment {
    let stretched = BoxFragment::new_with_writing_mode_override(
        BaseFragmentInfo {
            tag: box_.base.tag,
            flags: box_.base.flags,
        },
        box_.style().clone(),
        FragmentChildren::default(),
        size.to_physical_size(writing_mode),
        PhysicalBoxSides {
            padding: box_.padding(),
            border: box_.border(),
            margin: box_.margin(),
        },
        None,
        writing_mode,
    );
    Fragment::Box(std::sync::Arc::new(stretched))
}

fn place_hoisted_fragments(
    child: &mut LaidOutChild,
    inline_offset: Au,
    ascent: Au,
    containing_block: &ContainingBlock,
    positioning_context: &mut PositioningContext,
) {
    let metrics = child.metrics;
    let child_rect = rect(
        inline_offset,
        ascent - metrics.ascent,
        point(metrics.inline_size, metrics.ascent + metrics.descent),
    );
    child
        .positioning_context
        .adjust_static_position_of_hoisted_fragments(
            &child_rect,
            containing_block.style.writing_mode,
            PositioningContextLength::zero(),
        );
    positioning_context.append(child.positioning_context.clone());
}

/// The content box of a rule, painted as a `border-top`. WebRender snaps a border to whole device
/// pixels, where a background loses a sub-pixel bar.
fn rule_content_size(size: LogicalVec2<Au>) -> LogicalVec2<Au> {
    LogicalVec2 {
        inline: size.inline,
        block: (Au::from_px(1) - size.block).max(Au::zero()),
    }
}

fn rule_fragment(
    style: &Arc<ComputedValues>,
    size: LogicalVec2<Au>,
    writing_mode: WritingMode,
) -> Fragment {
    let mut rule = ComputedValues::initial_values_with_font_override(style.get_font().clone());
    // Only a block-level box gets its border painted by the paint traversal.
    Arc::make_mut(&mut rule).mutate_box().display = Display::Block;
    let color = Color::Absolute(*style.get_color());
    let border = Arc::make_mut(&mut rule).mutate_border();
    // The bar is the block-start border, whichever physical side that is.
    border.border_top_style = BorderStyle::Solid;
    border.border_right_style = BorderStyle::Solid;
    border.border_bottom_style = BorderStyle::Solid;
    border.border_left_style = BorderStyle::Solid;
    border.border_top_color = color.clone();
    border.border_right_color = color.clone();
    border.border_bottom_color = color.clone();
    border.border_left_color = color;
    // A bar is part of the box it belongs to, so it hides with it.
    Arc::make_mut(&mut rule).mutate_inherited_box().visibility =
        style.get_inherited_box().visibility;
    let sides = PhysicalBoxSides::from_logical(
        LogicalSides::default(),
        LogicalSides {
            block_start: size.block,
            ..LogicalSides::default()
        },
        LogicalSides::default(),
        writing_mode,
    );
    let fragment = BoxFragment::new_with_writing_mode_override(
        BaseFragmentInfo::anonymous(),
        rule,
        FragmentChildren::default(),
        rule_content_size(size).to_physical_size(writing_mode),
        sides,
        None,
        writing_mode,
    );
    Fragment::Box(std::sync::Arc::new(fragment))
}

/// One glyph run the math box paints itself. A stretched surd or fence is a list of glyph ids at
/// fixed positions, so it cannot be shaped from text.
fn glyph_run_fragment(
    style: &Arc<ComputedValues>,
    font: &MathFontRef,
    glyphs: Vec<PositionedGlyph>,
    size: LogicalVec2<Au>,
    writing_mode: WritingMode,
) -> Option<Fragment> {
    Some(Fragment::GlyphRun(std::sync::Arc::new(GlyphRunFragment {
        base: BaseFragment::new(
            BaseFragmentInfo::anonymous(),
            size.to_physical_size(writing_mode),
        ),
        style: SharedStyle::new(style.clone()),
        font: font.font()?.clone(),
        font_key: font.font_key()?,
        glyphs,
    })))
}

#[derive(Clone, Copy)]
struct Ctx<'a> {
    style: &'a ComputedValues,
    font: &'a MathFontRef,
    device_pixel: Au,
}

#[derive(Clone, Copy)]
struct Placement<'a> {
    centering: Au,
    ascent: Au,
    containing_block: &'a ContainingBlock<'a>,
}

impl Placement<'_> {
    /// The box of a glyph run, measured from the top left of the math box.
    fn run_rect(&self, run: &MathGlyphRun) -> LogicalRect<Au> {
        rect(
            self.centering + run.origin.x,
            self.ascent + run.origin.y,
            point(run.size.width, run.size.height),
        )
    }
}

#[derive(Clone, Copy)]
struct Painting<'a> {
    /// The container's own style, used to paint a run with no operator.
    style: &'a Arc<ComputedValues>,
    font: &'a MathFontRef,
    context: &'a LayoutContext<'a>,
    placement: Placement<'a>,
}

impl Painting<'_> {
    fn writing_mode(&self) -> WritingMode {
        self.placement.containing_block.style.writing_mode
    }

    /// The box of a rule, whose block offset is measured from the top of the math box.
    fn rect(&self, inline: Au, block: Au, size: LogicalVec2<Au>) -> LogicalRect<Au> {
        rect(
            self.placement.centering + inline,
            self.placement.ascent + block,
            size,
        )
    }
}

/// The metrics of the children laid out eagerly before calling [`layout_row`].
struct Metrics<'a> {
    /// The row the crate sees.
    row: &'a Row,
    /// The child index of each position of the algorithm.
    in_flow: &'a [usize],
    metrics: &'a [MathBoxMetrics],
    /// The padding, border and margin of each in-flow position. A stretched glyph stays inside
    /// them.
    pbm: Option<&'a [LogicalSides<Au>]>,
    /// The font a stretched operator is shaped with, absent where only metrics are wanted.
    font: Option<&'a MathFontRef>,
    /// What shaping a token needs, absent where only metrics are wanted.
    context: Option<&'a LayoutContext<'a>>,
    /// What laying a child out again with a target needs, absent where the children cannot move.
    relayout: Option<Relayout<'a>>,
}

#[derive(Clone, Copy)]
struct Relayout<'a> {
    /// The container's children and the child index of each in-flow position.
    children: &'a [MathChild],
    in_flow: &'a [usize],
    /// The child layouts the container places. The second pass replaces them.
    laid_out: &'a RefCell<Vec<LaidOutChild>>,
    context: &'a LayoutContext<'a>,
    containing_block: &'a ContainingBlock<'a>,
    axis: Au,
}

struct BoxLayout<'a> {
    container: &'a MathFormattingContext,
    layout: MathLayout,
    slots: Vec<Slot>,
    laid_out: Vec<LaidOutChild>,
    placement: Placement<'a>,
    /// The operator tree the row was read from, reused to paint each run.
    tree: OperatorTree,
    /// The box of each glyph run. A run replacing a child shares it with the child's box.
    run_rects: Vec<LogicalRect<Au>>,
}

impl BoxLayout<'_> {
    /// The fragments of the math box, in paint order.
    fn fragments(
        &mut self,
        painting: &Painting<'_>,
        positioning_context: &mut PositioningContext,
    ) -> Vec<FragmentAndLogicalRect> {
        let mut fragments = self.place(positioning_context);
        fragments.extend(self.paint_glyphs(painting, &self.tree));
        fragments.extend(self.paint_rules(painting));
        fragments
    }

    /// Places every child the crate placed, a stretched child painting its glyph run in place of
    /// its own content, and every out-of-flow child at the start of the math box.
    fn place(
        &mut self,
        positioning_context: &mut PositioningContext,
    ) -> Vec<FragmentAndLogicalRect> {
        let placement = self.placement;
        self.run_rects = self
            .layout
            .glyphs
            .iter()
            .map(|run| placement.run_rect(run))
            .collect();
        let mut stretched = vec![None; self.layout.children.len()];
        for (run, rect) in self.layout.glyphs.iter().zip(&mut self.run_rects) {
            let Some(index) = run.replaces else {
                continue;
            };
            // A run that replaces a child is the content of its box, so the child's padding and
            // border stay to its left. The run is baseline relative, so the block axis is already
            // in the content box.
            if let Some(&member) = self.slots.get(index).and_then(|slot| slot.members.first()) {
                rect.start_corner.inline += self.laid_out[member].pbm.inline_start;
            }
            stretched[index] = Some(*rect);
        }
        let mut fragments = Vec::with_capacity(self.layout.children.len());
        for placed in &self.layout.children {
            let Some(slot) = self.slots.get(placed.index) else {
                continue;
            };
            let inline = placement.centering + placed.offset.x;
            let baseline = placement.ascent + placed.offset.y;
            let Some(row) = &slot.row else {
                let Some(&member) = slot.members.first() else {
                    continue;
                };
                let glyph = stretched[placed.index];
                place_child(
                    &mut fragments,
                    &mut self.laid_out[member],
                    inline,
                    baseline,
                    glyph,
                    placement.containing_block,
                    positioning_context,
                );
                // A stretched child paints a box the queries have to find too, so the tree and the
                // box slot share it.
                if glyph.is_some() &&
                    let Some(fragment) = fragments.last()
                {
                    self.container.children[member].set_fragment(fragment.fragment.clone());
                }
                continue;
            };
            // A grouped slot is one child of the algorithm and several boxes, each at its own
            // offset inside the anonymous row.
            for child in &row.children {
                place_child(
                    &mut fragments,
                    &mut self.laid_out[slot.members[child.index]],
                    inline + child.offset.x,
                    baseline + child.offset.y,
                    None,
                    placement.containing_block,
                    positioning_context,
                );
            }
        }
        for (index, child) in self.laid_out.iter_mut().enumerate() {
            if self.container.children[index].in_flow() {
                continue;
            }
            let (centering, ascent) = (placement.centering, placement.ascent);
            place_hoisted_fragments(
                child,
                centering,
                ascent,
                placement.containing_block,
                positioning_context,
            );
            // The placeholder of an out-of-flow box stands where the box would have been, so that
            // it paints in tree order and its ancestor can pair it with the hoisted box.
            for fragment in &mut child.fragments {
                let mut fragment = fragment.clone();
                fragment.logical_rect.start_corner.inline += centering;
                fragment.logical_rect.start_corner.block += ascent - child.metrics.ascent;
                fragments.push(fragment);
            }
        }
        fragments
    }

    /// Paints the glyph runs the crate assembled, each with the font and colour of the operator it
    /// stands in for.
    fn paint_glyphs(
        &self,
        painting: &Painting<'_>,
        tree: &OperatorTree,
    ) -> Vec<FragmentAndLogicalRect> {
        let mut fragments = Vec::new();
        for (run, rect) in self.layout.glyphs.iter().zip(&self.run_rects) {
            let operator = run
                .replaces
                .and_then(|index| self.slots.get(index))
                .and_then(|slot| slot.members.first().copied())
                .and_then(|member| self.container.child_operator(tree, member));
            let own_font = operator.as_ref().map(|operator| {
                let context = painting.context;
                MathFontRef::new(&context.font_context, context.painter_id, &operator.style)
            });
            let font = own_font.as_ref().unwrap_or(painting.font);
            let style = operator
                .as_ref()
                .map_or(painting.style, |operator| &operator.style);
            let glyphs = run
                .glyphs
                .iter()
                // TODO: glyph offsets stay physical, which a vertical writing mode would need to
                // read as the logical axis.
                .map(|glyph| PositionedGlyph {
                    glyph: glyph.glyph.index(),
                    point: PhysicalPoint::new(glyph.inline, glyph.baseline),
                })
                .collect();
            let Some(fragment) =
                glyph_run_fragment(style, font, glyphs, rect.size, painting.writing_mode())
            else {
                continue;
            };
            fragments.push(FragmentAndLogicalRect::new(fragment, *rect));
        }
        fragments
    }

    /// Paints the rules the crate drew, as boxes whose only paint is a block-start border.
    fn paint_rules(&self, painting: &Painting<'_>) -> Vec<FragmentAndLogicalRect> {
        let mut fragments = Vec::new();
        for rule in &self.layout.rules {
            let size = point(rule.size.width, rule.size.height);
            // The border sits outside the content box, so the content starts below the bar.
            let rect = painting.rect(
                rule.offset.x,
                rule.offset.y + size.block,
                rule_content_size(size),
            );
            fragments.push(FragmentAndLogicalRect::new(
                rule_fragment(painting.style, size, painting.writing_mode()),
                rect,
            ));
        }
        fragments
    }
}

impl Metrics<'_> {
    fn get(&self, index: usize) -> MathLayout {
        MathLayout {
            // The base of a square root without content has no child to measure.
            metrics: self
                .metrics
                .get(index)
                .cloned()
                .unwrap_or_else(MathBoxMetrics::zero),
            children: Vec::new(),
            rules: Vec::new(),
            glyphs: Vec::new(),
        }
    }

    /// The child at `index` stretched to `target`, or `None` where it is not an operator the font
    /// can grow.
    fn stretched(
        &self,
        index: usize,
        text: Option<&str>,
        target: Option<StretchTarget>,
    ) -> Option<MathLayout> {
        let font = self.font?;
        let context = self.context?;
        let properties = self.row.properties.get(index).copied().flatten()?;
        if !self.replaces(index) {
            return None;
        }
        let RowChild::Operator { attributes, .. } = self.row.children.get(index)? else {
            return None;
        };
        let target = target?;
        let mut characters = text?.chars();
        let character = characters.next()?;
        if characters.next().is_some() {
            return None;
        }
        // A stretched operator is shaped with its own font, since an `<mo>` may set `font-family`
        // without the row inheriting it.
        let own_style = self
            .row
            .operators
            .get(index)
            .and_then(|operator| operator.as_ref())
            .map(|operator| operator.style.clone());
        let own_font = own_style
            .as_ref()
            .map(|style| MathFontRef::new(&context.font_context, context.painter_id, style));
        let font = own_font.as_ref().unwrap_or(font);
        let glyph = font.glyph(character)?;
        let mut layout = stretched_operator(font, glyph, properties, *attributes, target)?;
        // The glyph is the content of the operator's box, so its padding and border still surround
        // it.
        // <https://w3c.github.io/mathml-core/#box-model>
        let pbm = self.pbm.and_then(|pbm| pbm.get(index)).copied()?;
        layout.metrics.inline_size += pbm.inline_start + pbm.inline_end;
        layout.metrics.ascent += pbm.block_start;
        layout.metrics.descent += pbm.block_end;
        Some(layout)
    }

    /// The text of the child at `index`, when it is an operator.
    fn text(&self, index: usize) -> Option<&str> {
        match self.row.children.get(index)? {
            RowChild::Operator { text, .. } => Some(text),
            RowChild::Box { .. } => None,
        }
    }
    /// Whether a stretched run of the operator the child at `index` reduces to replaces the whole
    /// child, which a grouping wrapper of an inline-stretchy operator allows.
    fn replaces(&self, index: usize) -> bool {
        self.row
            .operators
            .get(index)
            .and_then(|operator| operator.as_ref())
            .is_some_and(|operator| operator.replaces)
    }

    /// The child at `index` laid out again with `target`, which is what a script of a construct
    /// needs, and the second layout replaces the one the container places.
    fn relayout(&self, index: usize, target: StretchTarget) -> Option<MathLayout> {
        let relayout = self.relayout?;
        let child_index = *relayout.in_flow.get(index)?;
        let child = relayout.children.get(child_index)?;
        child.set_stretch(Some(target));
        let laid_out = layout_child(
            child,
            relayout.context,
            relayout.containing_block,
            relayout.axis,
        );
        child.set_stretch(None);
        let metrics = laid_out.metrics.clone();
        *relayout.laid_out.borrow_mut().get_mut(child_index)? = laid_out;
        Some(MathLayout {
            metrics,
            children: Vec::new(),
            rules: Vec::new(),
            glyphs: Vec::new(),
        })
    }
}

impl ChildLayout for Metrics<'_> {
    /// The child at `index`, stretched to `target`, which is an operator over, under or beside its
    /// base growing to the width of that base.
    fn layout_child(&self, index: usize, stretch: Option<StretchTarget>) -> MathLayout {
        let text = self.text(index);
        self.stretched(index, text, stretch)
            .or_else(|| stretch.and_then(|target| self.relayout(index, target)))
            .unwrap_or_else(|| self.get(index))
    }
}

impl TokenShaper for Metrics<'_> {
    fn shape_token(&self, index: usize, text: &str, stretch: Option<StretchTarget>) -> MathLayout {
        self.stretched(index, Some(text), stretch)
            .unwrap_or_else(|| self.get(index))
    }
}

struct MathContainerBuilder<'a> {
    context: &'a LayoutContext<'a>,
    propagated_data: PropagatedBoxTreeData,
    children: Vec<MathChild>,
    /// The child index of the `mprescripts` element of an `mmultiscripts`, if it has one.
    prescripts: Option<usize>,
    /// Whether the element has more than one, which makes an `mmultiscripts` invalid.
    multiple_prescripts: bool,
}

impl<'dom> TraversalHandler<'dom> for MathContainerBuilder<'_> {
    fn handle_text(&mut self, info: &NodeAndStyleInfo<'dom>, text: BoxTreeString<'dom>) {
        // <https://w3c.github.io/mathml-core/#mathml-elements-and-attributes>
        if text.chars().all(char::is_whitespace) {
            return;
        }
        let mut builder = InlineFormattingContextBuilder::new(
            info,
            self.context,
            false, /* should_process_first_letter */
        );
        builder.push_text(text, info, info.node.text_node_selection());
        let Some(inline_formatting_context) = builder.finish(
            self.context,
            true,  /* has_first_formatted_line */
            false, /* is_single_line_text_input */
            info.style.to_bidi_level(),
        ) else {
            return;
        };
        self.children.push(MathChild::Text(
            BlockFormattingContext::from_block_container(
                BlockContainer::InlineFormattingContext(inline_formatting_context),
                BlockFormattingContextKind::new(info),
            ),
        ));
    }

    fn handle_element(
        &mut self,
        info: &NodeAndStyleInfo<'dom>,
        display: DisplayGeneratingBox,
        contents: Contents,
        box_slot: BoxSlot<'dom>,
    ) {
        // An absolutely positioned child has to be out of flow, or no ancestor positions it.
        // <https://drafts.csswg.org/css2/#positioning-scheme>
        let absolutely_positioned = matches!(
            info.style.get_box().position,
            Position::Absolute | Position::Fixed
        );
        let box_ = if absolutely_positioned {
            let absolute = AbsolutelyPositionedBox::construct(
                self.context,
                info,
                display.display_inside(),
                contents,
            );
            BlockLevelBox::OutOfFlowAbsolutelyPositionedBox(ArcRefCell::new(absolute))
        } else {
            BlockLevelBox::Independent(IndependentFormattingContext::construct(
                self.context,
                info,
                display.display_inside(),
                contents,
                self.propagated_data,
            ))
        };
        let box_ = ArcRefCell::new(box_);
        box_slot.set(LayoutBox::BlockLevel(box_.clone()));
        let element = info.node.as_element();
        let name = element.as_ref().map(|element| element.local_name());
        if name.is_some_and(|name| *name == local_name!("mprescripts")) {
            self.multiple_prescripts = self.prescripts.replace(self.children.len()).is_some();
        }
        self.children.push(MathChild::Box {
            box_,
            operator: operator_text(info.node),
            space_like: is_space_like(info.node),
            table: name.is_some_and(|name| *name == local_name!("mtable")),
            // `float` does not apply inside a math box, so a floated child keeps its place.
            // <https://w3c.github.io/mathml-core/#css-styling>
            in_flow: !absolutely_positioned,
        });
    }

    fn enter_display_contents(&mut self, _: SharedInlineStyles) {}

    fn leave_display_contents(&mut self) {}
}

pub(crate) fn is_math_cell(node: ServoLayoutNode<'_>) -> bool {
    mathml_element(node).is_some_and(|element| *element.local_name() == local_name!("mtd"))
}

/// The element of a node in the MathML namespace, whose name then says what it is.
fn mathml_element(node: ServoLayoutNode<'_>) -> Option<ServoLayoutElement<'_>> {
    node.as_element()
        .filter(|element| element.namespace() == &ns!(mathml))
}

/// The text an `<mo>` reads its dictionary properties from. An `<mo>` that holds an element is
/// still an operator, but reads the default properties, which no text gives.
/// <https://w3c.github.io/mathml-core/#dictionary-based-attributes>
fn operator_text(node: ServoLayoutNode<'_>) -> Option<String> {
    if !mathml_element(node).is_some_and(|element| *element.local_name() == local_name!("mo")) {
        return None;
    }
    let mut text = String::new();
    for child in node.flat_tree_children() {
        if child.is_element() {
            return Some(String::new());
        }
        if child.is_text_node() {
            text.push_str(&child.text_content());
        }
    }
    Some(text.trim().to_owned())
}

/// <https://w3c.github.io/mathml-core/#dfn-space-like>
fn is_space_like(node: ServoLayoutNode<'_>) -> bool {
    let Some(element) = mathml_element(node) else {
        // Anonymous text is not space-like, and whitespace only text never becomes a child.
        return false;
    };
    match role(element.local_name().as_ref()) {
        Role::SpaceLike => true,
        Role::Wrapper | Role::Grouping => {
            // TODO: an out-of-flow descendant counts as in flow here. The box tree would need the
            // computed style to tell them apart.
            node.flat_tree_children()
                .all(|child| match child.as_element() {
                    Some(_) => is_space_like(child),
                    None => child.text_content().chars().all(char::is_whitespace),
                })
        },
        _ => false,
    }
}
