//! The general strategy is just to use a plist for storage. Also, lots of
//! unwrapping.
//!
//! There are lots of other ways this could go, including something serde-like
//! where it gets serialized to more Rust-native structures, proc macros, etc.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::hash::Hash;
use std::num::ParseIntError;
use std::ops::RangeInclusive;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};
use std::{fs, path};

use crate::glyphdata::{Case, Category, GlyphData, GlyphsAppInfo, Subcategory, glyphs_app_parent};
use ascii_plist_derive::FromPlist;
use fontdrasil::types::WidthClass;
use indexmap::{IndexMap, IndexSet};
use kurbo::{Affine, CubicBez, Line, PathSeg, Point, QuadBez};
use log::{debug, warn};
use ordered_float::OrderedFloat;
use smol_str::SmolStr;

use crate::automatic_features;
use crate::error::Error;
use crate::plist::{FromPlist, Plist, Token, Tokenizer, VecDelimiters};

// Static set to track warnings we've already logged, to avoid repetition
static LOGGED_WARNINGS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Log a warning message only once per process lifetime
macro_rules! log_once_warn {
    ($($arg:tt)*) => {{
        if log::log_enabled!(log::Level::Warn) {
            let msg = format!($($arg)*);
            let mut logged = LOGGED_WARNINGS.lock().unwrap();
            if !logged.contains(&msg) {
                log::warn!("{}", msg);
                logged.insert(msg);
            }
        }
    }};
}

const V3_METRIC_NAMES: [&str; 6] = [
    "ascender",
    "baseline",
    "descender",
    "cap height",
    "x-height",
    "italic angle",
];

#[derive(Clone, Debug, Default, PartialEq, Hash)]
pub struct UserToDesignMapping(BTreeMap<String, AxisUserToDesignMap>);

#[derive(Clone, Debug, Default, PartialEq, Hash)]
pub struct AxisUserToDesignMap(Vec<(OrderedFloat<f64>, OrderedFloat<f64>)>);

/// A tidied up font from a plist.
///
/// Normalized representation of Glyphs 2/3 content
#[derive(Clone, Debug, Default, PartialEq, Hash)]
pub struct Font {
    /// Needed after parsing because a v2 layer's shape order differs from ours;
    /// see `shapes_in_file_order`.
    format_version: FormatVersion,
    pub units_per_em: u16,
    pub axes: Vec<Axis>,
    /// Whether the source names its own axes rather than relying on the defaults.
    ///
    /// glyphsLib keeps an axis that can't vary - one where every master and instance
    /// sits at the same spot - when the font has an "Axes" custom parameter naming it,
    /// on the grounds that the designer asked for it. A Glyphs 3 font synthesises that
    /// parameter from its own axis list, but only when the list is more than the
    /// default (Weight, Width) pair, and a Glyphs 2 font without the parameter falls
    /// back to the default axis definitions. So this is true exactly when glyphsLib
    /// would see a non-None "Axes" parameter.
    ///
    /// <https://github.com/googlefonts/glyphsLib/blob/v6.13.1/Lib/glyphsLib/builder/axes.py#L187-L191>
    /// <https://github.com/googlefonts/glyphsLib/blob/v6.13.1/Lib/glyphsLib/classes.py#L4890-L4907>
    pub declares_axes: bool,
    pub masters: Vec<FontMaster>,
    pub default_master_idx: usize,
    pub glyphs: BTreeMap<SmolStr, Glyph>,
    pub glyph_order: Vec<SmolStr>,
    // tag => (user:design) tuples
    pub axis_mappings: UserToDesignMapping,
    pub virtual_masters: Vec<BTreeMap<String, OrderedFloat<f64>>>,
    pub features: Vec<FeatureSnippet>,
    // Incliudes both default (English) and localized property names.
    // Maps property key (e.g., "familyNames") to list of (language code, value)
    pub all_names: BTreeMap<String, Vec<(String, String)>>,
    pub instances: Vec<Instance>,
    pub version_major: i32,
    pub version_minor: u32,
    pub date: Option<String>,

    // master id => { (name or class, name or class) => adjustment }
    pub kerning_ltr: Kerning,
    pub kerning_rtl: Kerning,

    pub custom_parameters: CustomParameters,
    pub user_data: BTreeMap<SmolStr, Plist>,
}

/// Custom parameter options that can be set on a glyphs font
#[derive(Clone, Debug, PartialEq, Hash, Default)]
pub struct CustomParameters {
    pub propagate_anchors: Option<bool>,
    /// Instance vendor and version: Glyphs applies these parameters in Glyphs 3
    /// files too (it has no instance vendor property).
    pub vendor_id: Option<String>,
    pub version_string: Option<String>,
    pub use_typo_metrics: Option<bool>,
    pub export_stat_table: Option<bool>,
    pub elidable_stat_axis_value_names: Vec<SmolStr>,
    pub style_names_as_stat_entries: Vec<SmolStr>,
    pub is_fixed_pitch: Option<bool>,
    pub fs_type: Option<u16>,
    pub has_wws_names: Option<bool>,
    pub typo_ascender: Option<i64>,
    pub typo_descender: Option<i64>,
    pub typo_line_gap: Option<i64>,
    pub win_ascent: Option<i64>,
    pub win_descent: Option<i64>,
    pub hhea_ascender: Option<i64>,
    pub hhea_descender: Option<i64>,
    pub hhea_line_gap: Option<i64>,
    pub vhea_ascender: Option<i64>,
    pub vhea_descender: Option<i64>,
    pub vhea_line_gap: Option<i64>,
    pub underline_thickness: Option<OrderedFloat<f64>>,
    pub underline_position: Option<OrderedFloat<f64>>,
    pub strikeout_position: Option<i64>,
    pub strikeout_size: Option<i64>,
    pub subscript_x_offset: Option<i64>,
    pub subscript_x_size: Option<i64>,
    pub subscript_y_offset: Option<i64>,
    pub subscript_y_size: Option<i64>,
    pub superscript_x_offset: Option<i64>,
    pub superscript_x_size: Option<i64>,
    pub superscript_y_offset: Option<i64>,
    pub superscript_y_size: Option<i64>,
    pub unicode_range_bits: Option<BTreeSet<u32>>,
    pub codepage_range_bits: Option<BTreeSet<u32>>,
    pub panose: Option<Vec<i64>>,

    // PostScript hinting parameters, as in the UFO fontinfo keys glyphsLib
    // writes them to
    pub blue_scale: Option<OrderedFloat<f64>>,
    pub blue_shift: Option<OrderedFloat<f64>>,
    pub blue_fuzz: Option<OrderedFloat<f64>>,
    pub force_bold: Option<bool>,
    pub family_blues: Option<Vec<OrderedFloat<f64>>>,
    pub family_other_blues: Option<Vec<OrderedFloat<f64>>>,
    pub postscript_weight_name: Option<SmolStr>,
    pub postscript_default_width_x: Option<OrderedFloat<f64>>,
    pub postscript_nominal_width_x: Option<OrderedFloat<f64>>,

    pub head_flags: Option<Vec<i64>>,
    pub lowest_rec_ppem: Option<i64>,
    pub hhea_caret_slope_run: Option<i64>,
    pub hhea_caret_slope_rise: Option<i64>,
    pub hhea_caret_offset: Option<i64>,
    pub vhea_caret_slope_run: Option<i64>,
    pub vhea_caret_slope_rise: Option<i64>,
    pub vhea_caret_offset: Option<i64>,
    pub meta_table: Option<MetaTableValues>,
    pub dont_use_production_names: Option<bool>,

    /// Name ID 18 for an interpolated instance. glyphsLib registers no Glyphs 3
    /// property for it, so it is only ever a custom parameter.
    /// <https://github.com/googlefonts/glyphsLib/blob/main/Lib/glyphsLib/builder/custom_params.py#L364-L448>
    pub compatible_full_name: Option<SmolStr>,

    // Master-level parameters for linking metrics to another master
    pub link_metrics_with_first_master: Option<bool>,
    pub link_metrics_with_master: Option<SmolStr>,
    // these fields are parsed via the config, but are stored
    // in the top-level `Font` struct
    pub virtual_masters: Option<Vec<BTreeMap<String, OrderedFloat<f64>>>>,
    pub glyph_order: Option<Vec<SmolStr>>,
    pub gasp_table: Option<BTreeMap<i64, i64>>,
    pub feature_for_feature_variations: Option<SmolStr>,
    pub color_palettes: Option<Vec<Vec<Color>>>,
    pub name_table_entries: Vec<NameTableEntry>,
    pub reencode_glyphs: Option<Vec<Reencoding>>,
    /// The pairs of glyphs swapped by 'Rename Glyphs', e.g. `a=a.sc`, every
    /// copy of the parameter's in order. Either side may hold one `*`
    /// wildcard, as in `*.ss01=*`.
    pub rename_glyphs: Option<Vec<(SmolStr, SmolStr)>>,
    /// The glyphs 'Remove Glyphs' leaves out of an instance, every copy of
    /// the parameter's in order: names, or patterns with `*` wildcards.
    pub remove_glyphs: Vec<SmolStr>,
    /// The glyphs 'Decompose Glyphs' turns into plain outlines in an
    /// instance, every copy of the parameter's in order.
    pub decompose_glyphs: Vec<SmolStr>,
    /// 'Keep Transformed Components': whether a static TrueType instance keeps
    /// its scaled, rotated or flipped components, which Glyphs otherwise
    /// decomposes.
    pub keep_transformed_components: Option<bool>,
    /// The tags of the features 'Remove Features' leaves out of an instance.
    pub remove_features: Vec<SmolStr>,
    /// The feature tag and new code of each 'Replace Feature', in order.
    pub replace_feature: Vec<(SmolStr, String)>,
    /// The prefix name and new code of each 'Replace Prefix', in order.
    pub replace_prefix: Vec<(SmolStr, String)>,
    /// 'Export COLR Table': whether an instance's color layers go to COLR
    /// and CPAL.
    pub export_colr_table: Option<bool>,
    /// 'Color Layers to COLR', which an instance turns off with the table.
    pub color_layers_to_colr: Option<bool>,
    /// 'Export SVG Table': whether an instance's color layers go to an SVG
    /// table.
    pub export_svg_table: Option<bool>,
    /// 'Color Layers to SVG', which an instance turns on with the table.
    pub color_layers_to_svg: Option<bool>,
    /// 'Color Palette for SVG': the palette an SVG table's colors come from.
    pub color_palette_for_svg: Option<i64>,
    /// 'Color Palette for CPAL', read so it isn't reported as unknown; fontc
    /// writes every palette to CPAL.
    pub color_palette_for_cpal: Option<i64>,
}

/// One entry of the 'Reencode Glyphs' instance parameter, e.g. `smiley=E100`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Reencoding {
    pub glyph: SmolStr,
    /// The glyph's new codepoints; none clears them.
    pub codepoints: Vec<u32>,
}

impl FromStr for Reencoding {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((glyph, codepoints)) = s.split_once('=') else {
            return Err(format!("expected 'glyph=codepoint', found '{s}'"));
        };
        let codepoints = codepoints
            .split(',')
            .map(str::trim)
            .filter(|hex| !hex.is_empty())
            .map(|hex| u32::from_str_radix(hex, 16).map_err(|e| format!("'{hex}' in '{s}': {e}")))
            .collect::<Result<_, _>>()?;
        Ok(Reencoding {
            glyph: glyph.trim().into(),
            codepoints,
        })
    }
}

/// Values for the 'meta Table' custom parameter
#[derive(Clone, Debug, PartialEq, Hash, Default)]
pub struct MetaTableValues {
    pub dlng: Vec<SmolStr>,
    pub slng: Vec<SmolStr>,
}

impl MetaTableValues {
    fn from_plist(plist: &Plist) -> Option<Self> {
        let mut ret = MetaTableValues::default();
        let as_array = plist.as_array()?;
        for item in as_array {
            let tag = item.get("tag").and_then(Plist::as_str)?;
            let data = item.get("data").and_then(Plist::as_str)?;
            let data = data
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(SmolStr::new)
                .collect();

            match tag {
                "dlng" => ret.dlng = data,
                "slng" => ret.slng = data,
                _ => log_once_warn!("Unknown meta table tag '{tag}'"),
            }
        }

        if ret.dlng.len() + ret.slng.len() > 0 {
            Some(ret)
        } else {
            None
        }
    }
}

/// master id => { (name or class, name or class) => adjustment }
#[derive(Clone, Debug, Default, PartialEq, Hash)]
pub struct Kerning(BTreeMap<String, BTreeMap<(SmolStr, SmolStr), OrderedFloat<f64>>>);

impl Kerning {
    pub fn get(&self, master_id: &str) -> Option<&BTreeMap<(SmolStr, SmolStr), OrderedFloat<f64>>> {
        self.0.get(master_id)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    pub fn iter(
        &self,
    ) -> impl Iterator<Item = (&String, &BTreeMap<(SmolStr, SmolStr), OrderedFloat<f64>>)> {
        self.0.iter()
    }

    fn retain_masters(&mut self, keep: impl Fn(&str) -> bool) {
        self.0.retain(|master_id, _| keep(master_id));
    }

    /// Rename the glyphs in kerning exceptions; groups are left alone.
    fn rename_glyphs(&mut self, new_names: &HashMap<SmolStr, SmolStr>) {
        let rename = |side: SmolStr| new_names.get(&side).cloned().unwrap_or(side);
        for kerns in self.0.values_mut() {
            *kerns = std::mem::take(kerns)
                .into_iter()
                .map(|((left, right), value)| ((rename(left), rename(right)), value))
                .collect();
        }
    }

    fn insert(
        &mut self,
        master_id: String,
        lhs_class_or_group: SmolStr,
        rhs_class_or_group: SmolStr,
        kern: f64,
    ) {
        *self
            .0
            .entry(master_id)
            .or_default()
            .entry((lhs_class_or_group, rhs_class_or_group))
            .or_default() = kern.into();
    }
}

/// Hand-parse because it's a bit weird
impl FromPlist for Kerning {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        let mut kerning = Kerning::default();

        tokenizer.eat(b'{')?;

        loop {
            if tokenizer.eat(b'}').is_ok() {
                break;
            }

            // parse string-that-is-master-id = {
            let master_id: String = tokenizer.parse()?;
            tokenizer.eat(b'=')?;

            // The map for the master
            tokenizer.eat(b'{')?;
            loop {
                if tokenizer.eat(b'}').is_ok() {
                    break;
                }
                let lhs_name_or_class: SmolStr = tokenizer.parse()?;
                tokenizer.eat(b'=')?;
                tokenizer.eat(b'{')?;

                // rhs name = value pairs
                loop {
                    if tokenizer.eat(b'}').is_ok() {
                        break;
                    }

                    let rhs_name_or_class: SmolStr = tokenizer.parse()?;
                    tokenizer.eat(b'=')?;
                    let value: f64 = tokenizer.parse()?;
                    tokenizer.eat(b';')?;

                    kerning.insert(
                        master_id.clone(),
                        lhs_name_or_class.clone(),
                        rhs_name_or_class,
                        value,
                    );
                }
                tokenizer.eat(b';')?;
            }

            tokenizer.eat(b';')?;
        }

        Ok(kerning)
    }
}

/// A chunk of FEA code
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FeatureSnippet {
    pub content: String,
    /// If `true` the content should be ignored.
    pub disabled: bool,
    kind: FeatureKind,
    /// Whether Glyphs generates this code itself (`automatic = 1`), and so
    /// regenerates it for an instance whose glyphs differ from the font's.
    automatic: bool,
}

/// The class, prefix or feature a [`FeatureSnippet`] comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FeatureKind {
    Class,
    /// A prefix, by name.
    Prefix(SmolStr),
    /// A feature, by tag.
    Feature(SmolStr),
}

impl FeatureSnippet {
    fn new(kind: FeatureKind, content: String, disabled: bool, automatic: bool) -> Self {
        FeatureSnippet {
            content,
            disabled,
            kind,
            automatic,
        }
    }

    pub fn str_if_enabled(&self) -> Option<&str> {
        (!self.disabled).then_some(&self.content)
    }
}

#[derive(Clone, Default, Debug, PartialEq, Hash)]
pub struct Glyph {
    pub name: SmolStr,
    pub export: bool,
    pub layers: Vec<Layer>,
    pub bracket_layers: Vec<Layer>,
    /// The codepoints, in the order listed in the source
    pub unicode: Vec<u32>,
    /// The left kerning group
    pub left_kern: Option<SmolStr>,
    /// The right kerning group
    pub right_kern: Option<SmolStr>,
    pub category: Option<Category>,
    pub sub_category: Option<Subcategory>,
    /// What Glyphs.app 4 says of this glyph where the source stores nothing,
    /// which FEA glyph predicates compare: its glyph info
    /// ([`GlyphData::glyphs_app_info`]), or for some multi-suffix names the
    /// values of another glyph ([`glyphs_app_parent`]). It can differ from
    /// [`Self::category`], which follows glyphsLib.
    pub glyphs_app_info: GlyphsAppInfo,
    pub production_name: Option<SmolStr>,
    /// If this is a smart component, these are the axe names -> user coords
    pub smart_component_axes: BTreeMap<SmolStr, RangeInclusive<i64>>,
    /// What the source itself said about this glyph, before any of our fallbacks.
    ///
    /// See [`SourceGlyphInfo`]: FEA glyph predicates compare these where the
    /// source set them, and the cooked values only where it did not.
    pub source_info: SourceGlyphInfo,
    /// Whether the glyph whose drawing this is exports in the source.
    ///
    /// It belongs to the drawing, which 'Rename Glyphs' can give a name that
    /// exports. Glyphs' SVG table leaves out a drawing that came from a glyph
    /// that doesn't export (with `*.cv02=*`, `a` drawn by an `export = 0`
    /// `a.cv02` gets no SVG document).
    pub drawing_exports: bool,
}

/// The glyph attributes a Glyphs.app source stores, exactly as it stored them.
///
/// [`Glyph::category`] and [`Glyph::sub_category`] are *cooked*: parsed, and
/// filled in from the glyph data when the source leaves them out. A FEA glyph
/// predicate token (`$[category == "Letter"]`) compares what Glyphs.app does:
/// the stored string, exactly as written even when we don't know it, and only
/// failing that [`Glyph::glyphs_app_info`]. So the raw strings are kept here.
#[derive(Clone, Default, Debug, PartialEq, Eq, Hash)]
pub struct SourceGlyphInfo {
    /// `category = Letter;`, unparsed; `None` if the source did not set it.
    pub category: Option<SmolStr>,
    /// `subCategory = Ligature;`, unparsed; `None` if the source did not set it.
    pub sub_category: Option<SmolStr>,
    /// `case = lower;`, unparsed; `None` if the source did not set it.
    pub case: Option<SmolStr>,
}

impl Glyph {
    /// The category, subcategory and case Glyphs.app gives this glyph: what
    /// the source stores, else [`Self::glyphs_app_info`].
    pub fn glyphs_app_values(&self) -> GlyphsAppInfo {
        fn stored<T: FromStr>(value: &Option<SmolStr>) -> Option<T> {
            value.as_deref().and_then(|value| T::from_str(value).ok())
        }
        let info = self.glyphs_app_info;
        GlyphsAppInfo {
            category: stored(&self.source_info.category).unwrap_or(info.category),
            subcategory: stored(&self.source_info.sub_category).or(info.subcategory),
            case: stored::<Case>(&self.source_info.case).unwrap_or(info.case),
        }
    }

    pub fn is_nonspacing_mark(&self) -> bool {
        matches!(
            (self.category, self.sub_category),
            (Some(Category::Mark), Some(Subcategory::Nonspacing))
        )
    }

    pub fn has_components(&self) -> bool {
        self.layers
            .iter()
            .chain(self.bracket_layers.iter())
            .flat_map(Layer::components)
            .next()
            .is_some()
    }

    /// Swap everything that belongs to the drawing with `other`.
    ///
    /// The name, codepoints, export flag and production name stay, as in
    /// Glyphs. The categories move, even where they come from the name.
    fn swap_data(&mut self, other: &mut Glyph) {
        let Glyph {
            name: _,
            export: _,
            unicode: _,
            production_name: _,
            layers,
            bracket_layers,
            left_kern,
            right_kern,
            category,
            sub_category,
            glyphs_app_info,
            smart_component_axes,
            source_info,
            drawing_exports,
        } = self;
        std::mem::swap(layers, &mut other.layers);
        std::mem::swap(bracket_layers, &mut other.bracket_layers);
        std::mem::swap(left_kern, &mut other.left_kern);
        std::mem::swap(right_kern, &mut other.right_kern);
        std::mem::swap(category, &mut other.category);
        std::mem::swap(sub_category, &mut other.sub_category);
        std::mem::swap(glyphs_app_info, &mut other.glyphs_app_info);
        std::mem::swap(smart_component_axes, &mut other.smart_component_axes);
        // what the source said of the categories moves with them
        std::mem::swap(source_info, &mut other.source_info);
        std::mem::swap(drawing_exports, &mut other.drawing_exports);
    }
}

impl fontdrasil::util::CompositeLike for Glyph {
    fn name(&self) -> SmolStr {
        self.name.clone()
    }

    fn has_components(&self) -> bool {
        Glyph::has_components(self)
    }

    fn component_names(&self) -> impl Iterator<Item = SmolStr> {
        self.layers
            .iter()
            .chain(self.bracket_layers.iter())
            .flat_map(|layer| layer.shapes.iter())
            .filter_map(|shape| match shape {
                Shape::Path(..) => None,
                Shape::Component(c) => Some(c.name.clone()),
            })
    }
}

/// Whether a given layer of a smart component is at the min or max of a given axis.
#[derive(Clone, Debug, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AxisPole {
    /// this layer is at the minimum value for this property
    Min,
    /// this layer is at the maximum value for this property
    Max,
}

/// A hint in a Glyphs layer (e.g., corner component, stem hint, etc.)
#[derive(Clone, Debug, Default, PartialEq, FromPlist)]
pub struct RawHint {
    #[fromplist(alt_name = "type")]
    hint_type: SmolStr,
    name: SmolStr,
    origin: RawHint2Tuple, // (shape_index, node_index)
    scale: Option<RawHint2Tuple>,
    options: i64, // Alignment option for corner components
}

// we use a custom type because the data has a different shape between
// glyphs formats
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RawHint2Tuple {
    x: f64,
    y: f64,
}

impl FromPlist for RawHint2Tuple {
    fn parse(tokenizer: &mut Tokenizer) -> Result<Self, crate::plist::Error> {
        if matches!(tokenizer.peek(), Ok(Token::String(_))) {
            let s = tokenizer.parse::<SmolStr>().unwrap();
            // format2 is a string, like "{0, 3}"
            let s = s.trim_matches(['{', '}']);
            let Some((x, y)) = s.split_once(',') else {
                return Err(crate::plist::Error::ExpectedComma);
            };
            let x = x
                .trim()
                .parse()
                .map_err(|_| crate::plist::Error::ExpectedNumber)?;
            let y = y
                .trim()
                .parse()
                .map_err(|_| crate::plist::Error::ExpectedNumber)?;
            return Ok(RawHint2Tuple { x, y });
        }

        let origin: Vec<f64> = tokenizer.parse()?;
        Ok(RawHint2Tuple {
            x: origin.first().copied().unwrap_or_default(),
            y: origin.get(1).copied().unwrap_or_default(),
        })
    }
}

impl RawHint {
    fn to_hint(&self) -> Result<Hint, Error> {
        let type_ = match self.hint_type.as_str() {
            "Corner" => HintType::Corner,
            "Cap" => HintType::Cap,
            "Stem" => HintType::Stem,
            "TTStem" => HintType::TTStem,
            _other => {
                log::info!("unhandled hint type '{_other}'");
                HintType::Unknown
            }
        };

        let shape_index = self.origin.x as usize;
        let node_index = self.origin.y as usize;

        let scale = self
            .scale
            .map(|RawHint2Tuple { x, y }| Scale::new(x, y))
            .unwrap_or_default();

        let alignment = match self.options {
            0 => Alignment::OutStroke,
            1 => Alignment::InStroke,
            2 => Alignment::Middle,
            3 => Alignment::Unused,
            4 => Alignment::Unaligned,
            _other => {
                // doesn't seem worth it to fail for this, easy to imagine
                // new variants added in the future
                log::info!("unexpected hint option '{_other}'");
                Default::default()
            }
        };

        Ok(Hint {
            type_,
            name: self.name.clone(),
            shape_index,
            node_index,
            scale,
            alignment,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Hash)]
pub struct Hint {
    pub type_: HintType,
    pub name: SmolStr,
    pub shape_index: usize,
    pub node_index: usize,
    pub scale: Scale,
    pub alignment: Alignment,
}

#[derive(Debug, Clone, PartialEq, Hash)]
pub struct Scale {
    pub x: OrderedFloat<f64>,
    pub y: OrderedFloat<f64>,
}

impl Default for Scale {
    fn default() -> Self {
        Self {
            x: 1.0.into(),
            y: 1.0.into(),
        }
    }
}

impl Scale {
    fn new(x: f64, y: f64) -> Self {
        Self {
            x: x.into(),
            y: y.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Hash)]
#[non_exhaustive]
pub enum HintType {
    Corner,
    // other hint types are currently unused
    Stem,
    Cap,
    TTStem,
    // catch all, we don't want to fail parsing unknwon variants,
    Unknown,
}

/// How to align a corner component to the attaching node
#[derive(Debug, Clone, Copy, Default, PartialEq, Hash)]
#[non_exhaustive]
pub enum Alignment {
    // glyphs calls this 'left'
    #[default]
    OutStroke,
    // glyphs calls this 'right'
    InStroke,
    Middle,
    Unused,
    Unaligned,
}

#[derive(Debug, Default, Clone, PartialEq, Hash)]
pub struct Layer {
    pub layer_id: String,
    pub associated_master_id: Option<String>,
    pub width: OrderedFloat<f64>,
    pub vert_width: Option<OrderedFloat<f64>>,
    pub vert_origin: Option<OrderedFloat<f64>>,
    pub shapes: Vec<Shape>,
    pub anchors: Vec<Anchor>,
    pub attributes: LayerAttributes,
    /// If this layer is part of a smart component, this defines its location.
    ///
    /// Smart component layers can only be defined at the min or max of a given
    /// axis.
    pub smart_component_positions: BTreeMap<SmolStr, AxisPole>,
    /// Hints for this layer (e.g., corner components, stem hints, etc.)
    pub hints: Vec<Hint>,
    /// Whether open corners were erased before applying corner components.
    ///
    /// Glyphs doesn't erase them again once the corners are applied.
    pub open_corners_erased: bool,
}

impl Layer {
    pub fn is_master(&self) -> bool {
        self.associated_master_id.is_none()
    }

    /// associated master id if set, else layer id
    pub fn master_id(&self) -> &str {
        self.associated_master_id
            .as_deref()
            .unwrap_or(&self.layer_id)
    }

    pub fn is_intermediate(&self) -> bool {
        self.associated_master_id.is_some() && !self.attributes.coordinates.is_empty()
    }

    pub fn is_color(&self) -> bool {
        self.attributes.color || self.attributes.color_palette.is_some()
    }

    pub(crate) fn components(&self) -> impl Iterator<Item = &Component> + '_ {
        self.shapes.iter().filter_map(|shape| match shape {
            Shape::Path(_) => None,
            Shape::Component(comp) => Some(comp),
        })
    }

    /// NOTE: panics if called on a non-bracket layer
    fn bracket_info(&self, axes: &[Axis]) -> BTreeMap<String, AxisRule> {
        assert!(
            !self.attributes.axis_rules.is_empty(),
            "all bracket layers have axis rules"
        );
        axes.iter()
            .zip(&self.attributes.axis_rules)
            .map(|(axis, rule)| (axis.tag.clone(), rule.clone()))
            .collect()
    }

    fn axis_rules_sort_key(&self) -> Vec<(OrderedFloat<f64>, OrderedFloat<f64>)> {
        self.attributes
            .axis_rules
            .iter()
            .map(|ax| {
                (
                    ax.min.unwrap_or(f64::NEG_INFINITY.into()),
                    ax.max.unwrap_or(f64::INFINITY.into()),
                )
            })
            .collect()
    }

    pub(crate) fn get_anchor_pt(&self, anchor_name: &str) -> Option<Point> {
        self.anchors
            .iter()
            .find(|a| a.name == anchor_name)
            .map(|a| a.pos)
    }
    // TODO add is_alternate, is_color, etc.
}

#[derive(Clone, Default, Debug, PartialEq, Hash)]
pub struct LayerAttributes {
    pub coordinates: Vec<OrderedFloat<f64>>,
    pub color: bool,
    // in the same order that axes are declared for the font
    pub axis_rules: Vec<AxisRule>,
    pub color_palette: Option<i64>,
}

#[derive(Clone, Default, FromPlist, Debug, PartialEq, Eq, Hash)]
pub struct AxisRule {
    // if missing, assume default min/max for font
    pub min: Option<OrderedFloat<f64>>,
    pub max: Option<OrderedFloat<f64>>,
}

impl AxisRule {
    /// Parse an AxisRule from a glyphs v2 layer name.
    ///
    /// See <https://glyphsapp.com/learn/alternating-glyph-shapes> for an
    /// overview of the naming conventions.
    fn from_layer_name(name: &str) -> Option<Self> {
        // the pattern can either be "$name [100]" or "$name ]100]"
        // (python uses a regex for this:)
        // https://github.com/googlefonts/glyphsLib/blob/c4db6b981d/Lib/glyphsLib/classes.py#L3938
        let idx = name.find([']', '['])?;
        let reversed = name.as_bytes()[idx] == b']';
        let tail = name.get(idx + 1..)?;
        let (value, _) = tail.split_once(']')?;
        let value = str::parse::<u32>(value.trim()).ok()?;
        let value = OrderedFloat(value as f64);
        let (min, max) = if reversed {
            (None, Some(value))
        } else {
            (Some(value), None)
        };
        Some(AxisRule { min, max })
    }
}

/// Placeholder for a v4 `-` layer coordinate, "the default value for this axis".
///
/// Only ever seen between parsing a layer and building it.
const DEFAULT_COORDINATE: f64 = f64::NAN;

// hand-parse because they can take multiple shapes
impl FromPlist for LayerAttributes {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        let mut coordinates = Vec::new();
        let mut color = false;
        let mut axis_rules = Vec::new();
        let mut color_palette = None;

        tokenizer.eat(b'{')?;

        loop {
            if tokenizer.eat(b'}').is_ok() {
                break;
            }

            let key: String = tokenizer.parse()?;
            tokenizer.eat(b'=')?;
            match key.as_str() {
                "coordinates" => {
                    // v4 writes "-" for "the default value for this axis";
                    // it is a placeholder until RawLayer::build resolves it
                    coordinates = tokenizer
                        .parse::<Vec<Plist>>()?
                        .into_iter()
                        .map(|coord| match coord.as_str() {
                            Some("-") => Ok(OrderedFloat(DEFAULT_COORDINATE)),
                            _ => coord
                                .as_f64()
                                .map(OrderedFloat)
                                .ok_or(crate::plist::Error::ExpectedNumber),
                        })
                        .collect::<Result<_, _>>()?
                }
                "color" => color = tokenizer.parse()?,
                "axisRules" => axis_rules = tokenizer.parse()?,
                "colorPalette" => {
                    // colorPalette can be a palette index or the string "*"
                    // which should be parsed as the special palette index
                    // 0xFFFF (foreground color)
                    let value = match tokenizer.peek()?.as_str() {
                        Some("*") => {
                            tokenizer.lex()?;
                            0xFFFF
                        }
                        _ => tokenizer.parse()?,
                    };
                    color_palette = Some(value);
                }
                // skip unsupported attributes for now
                // TODO: match the others
                _ => tokenizer.skip_rec()?,
            }
            tokenizer.eat(b';')?;
        }

        Ok(LayerAttributes {
            coordinates,
            color,
            axis_rules,
            color_palette,
        })
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Hash, FromPlist)]
pub struct ShapeAttributes {
    pub gradient: Option<Gradient>,
    pub fill_color: Option<Color>,
    /// The stroke Glyphs draws the path with, if it has one: a stroke width
    /// or height in its `attr`. Glyphs exports the outline around the path,
    /// not the path. A stroke position or line caps alone, which sources keep
    /// on filled paths (Merriweather's `Eng` has `strokePos = 0`), don't make
    /// one.
    pub stroke: Option<PathStroke>,
}

/// A path's stroke, as its `attr` gives it: each value as written, quoted or
/// not, and `None` where the file has none.
///
/// The file stores the line the stroke follows; Glyphs expands it into an
/// outline on export (see the `glyphs-stroke` crate).
#[derive(Clone, Default, Debug, PartialEq, Eq, Hash, FromPlist)]
pub struct PathStroke {
    /// `strokeWidth`: the thickness across a vertical stroke.
    pub width: Option<OrderedFloat<f64>>,
    /// `strokeHeight`: the thickness across a horizontal stroke; Glyphs uses
    /// the width when there is none.
    pub height: Option<OrderedFloat<f64>>,
    /// `strokePos`: 0 (or none) centered on the path, 1 on its left, -1 on its
    /// right.
    pub position: Option<OrderedFloat<f64>>,
    /// `lineCapStart`: 0 (or none) butt, 1 round, 2 round inset, 3 square, 4
    /// cut along the nearer axis.
    pub line_cap_start: Option<OrderedFloat<f64>>,
    /// `lineCapEnd`, as `line_cap_start`.
    pub line_cap_end: Option<OrderedFloat<f64>>,
    /// `fill`: a closed path is also filled, so only its outer edge shows.
    pub fill: bool,
}

impl ShapeAttributes {
    pub fn colors(&self) -> impl Iterator<Item = &Color> {
        self.gradient
            .iter()
            .flat_map(|g| g.colors())
            .chain(self.fill_color.iter())
    }
}

/// A shape's gradient fill.
///
/// Points are relative to the shape's bounding box, 0..1 on each axis.
#[derive(Clone, Default, Debug, PartialEq, Eq, Hash, FromPlist)]
pub struct Gradient {
    pub start: Vec<OrderedFloat<f64>>,
    pub end: Vec<OrderedFloat<f64>>,
    pub colors: Vec<ColorStop>,
    /// `""` for linear; `"circle"` for a Glyphs 3 radial gradient, one circle
    /// centered at `start` that reaches the farthest corner of the bounding box;
    /// `"radial"` for a Glyphs 4 radial gradient, from a circle centered at
    /// `start` to one centered at `end`, with radii given by `start_radius`
    /// and `end_radius`
    #[fromplist(key = "type")]
    pub style: String,
    /// The radius of the `"radial"` start circle, relative to the bounding box:
    /// a multiple of the square root of its width times its height
    pub start_radius: Option<OrderedFloat<f64>>,
    /// The radius of the `"radial"` end circle, relative like `start_radius`
    pub end_radius: Option<OrderedFloat<f64>>,
}

impl Gradient {
    fn colors(&self) -> impl Iterator<Item = &Color> {
        self.colors.iter().map(|c| &c.color)
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: i64,
    pub g: i64,
    pub b: i64,
    pub a: i64,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct ColorStop {
    pub color: Color,
    // The position on the color line, see <https://learn.microsoft.com/en-us/typography/opentype/spec/colr#color-lines>
    pub stop_offset: OrderedFloat<f64>,
}

impl Color {
    pub fn rgba(r: i64, g: i64, b: i64, a: i64) -> Self {
        Self { r, g, b, a }
    }

    pub(crate) fn from_glyphs_color(colors: &[i64]) -> Result<Self, crate::plist::Error> {
        // See <https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577f456d64ebe9993818770e170454/Lib/glyphsLib/builder/common.py#L41-L50>
        match *colors {
            // Grayscale
            [black, alpha] => Ok(Color::rgba(black, black, black, alpha)),
            // RGBA
            [r, g, b, a] => Ok(Color::rgba(r, g, b, a)),
            // 5 is CMYK, match python by not supporting that
            _ => Err(crate::plist::Error::UnexpectedNumberOfValues {
                value_type: "grayscale (2) or rgba (4)",
                actual: colors.len(),
            }),
        }
    }
}

// hand-parse because it's a list of inconsistent types
impl FromPlist for Color {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        let colors = tokenizer.parse::<Vec<i64>>()?;
        Color::from_glyphs_color(&colors)
    }
}

// hand-parse because it's a list of inconsistent types
impl FromPlist for ColorStop {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        tokenizer.eat(b'(')?;

        let color = Color::parse(tokenizer)?;
        tokenizer.eat(b',')?;
        let stop_offset = tokenizer.parse::<f64>()?;
        tokenizer.eat(b')')?;

        Ok(ColorStop {
            color,
            stop_offset: stop_offset.into(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Hash)]
pub enum Shape {
    Path(Path),
    Component(Component),
}

impl Shape {
    pub fn attributes(&self) -> &ShapeAttributes {
        match self {
            Shape::Path(p) => &p.attributes,
            Shape::Component(c) => &c.attributes,
        }
    }

    pub(crate) fn as_path(&self) -> Option<&Path> {
        match self {
            Shape::Path(path) => Some(path),
            _ => None,
        }
    }

    pub(crate) fn as_component(&self) -> Option<&Component> {
        match self {
            Shape::Component(component) => Some(component),
            _ => None,
        }
    }

    /// If the shape is a path, reverse it
    ///
    /// In Glyphs, the last node in the node list is the "start" node of a
    /// closed contour (see `to_ir_path`). A naive `reverse()` would move the
    /// start node to position 0, so `to_ir_path` would pick the wrong start.
    ///
    /// Python's `GSPath.reverse()` (which works via segments) is equivalent to
    /// `reverse() + rotate_left(1)`, which keeps the start node at the last
    /// position. We match that here.
    ///
    /// Note: this logic is only correct for closed paths. For open paths the
    /// start node is `nodes[0]` (see `to_ir_path`), so a plain `reverse()`
    /// without rotation would be correct. Python's segment-based `reverse()`
    /// also appears to mishandle open paths (it silently drops the new start
    /// node via `setSegments`). In practice this method is only called when
    /// handling smart components, which are always closed?
    ///
    /// <https://github.com/googlefonts/glyphsLib/blob/d42d3b15/Lib/glyphsLib/classes.py#L2369>
    pub(crate) fn reverse(&mut self) {
        if let Shape::Path(path) = self {
            path.reverse();
            if path.closed && !path.nodes.is_empty() {
                path.nodes.rotate_left(1);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Hash)]
enum FormatVersion {
    #[default]
    V2,
    V3,
    /// Written by Glyphs 4.1 and later.
    ///
    /// <https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs4/GlyphsFileFormat/GlyphsFileFormatv4.md>
    V4,
}

// The font you get directly from a plist, minimally modified
// Types chosen specifically to accomodate plist translation.
#[derive(Default, Debug, PartialEq, FromPlist)]
#[allow(non_snake_case)]
struct RawFont {
    #[fromplist(key = ".formatVersion")]
    format_version: FormatVersion,
    units_per_em: Option<i64>,
    metrics: Vec<RawMetric>,
    stems: Vec<RawStem>, // v3; masters carry the values
    family_name: String,
    date: Option<String>,
    copyright: Option<String>,
    designer: Option<String>,
    designerURL: Option<String>,
    manufacturer: Option<String>,
    manufacturerURL: Option<String>,
    versionMajor: Option<i64>,
    versionMinor: Option<i64>,
    axes: Vec<Axis>,
    glyphs: Vec<RawGlyph>,
    font_master: Vec<RawFontMaster>,
    instances: Vec<RawInstance>,
    feature_prefixes: Vec<RawFeature>,
    features: Vec<RawFeature>,
    classes: Vec<RawFeature>,
    properties: Vec<RawName>,
    #[fromplist(alt_name = "kerning")]
    kerning_LTR: Kerning,
    kerning_RTL: Kerning,
    /// v4 contextual kerning, which we don't support
    kerning_context: BTreeMap<SmolStr, Plist>,
    custom_parameters: RawCustomParameters,
    numbers: Vec<NumberName>,
    user_data: BTreeMap<SmolStr, Plist>,
}

/// The `kerning.plist` of a v4 package
#[derive(Default, Debug, PartialEq, FromPlist)]
#[allow(non_snake_case)]
struct RawKerning {
    kerning_LTR: Kerning,
    kerning_RTL: Kerning,
    kerning_context: BTreeMap<SmolStr, Plist>,
}

#[derive(Default, Debug, PartialEq, FromPlist)]
struct NumberName {
    name: SmolStr,
}

// we use a vec of tuples instead of a map because there can be multiple
// values for the same name (e.g. 'Virtual Master')
#[derive(Clone, Default, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RawCustomParameters(Vec<RawCustomParameterValue>);

#[derive(Clone, Default, Debug, PartialEq, Eq, Hash, FromPlist)]
struct RawCustomParameterValue {
    name: SmolStr,
    value: Plist,
    disabled: Option<bool>,
}

impl RawCustomParameterValue {
    /// Returns true if this parameter has been taken
    ///
    /// We use a special sentinel value to indicate that a parameter has been handled
    /// specially and shouldn't be parsed as/stored in CustomParameters.
    fn taken(&self) -> bool {
        self == &Self::default()
    }
}

impl FromPlist for FormatVersion {
    fn parse(tokenizer: &mut Tokenizer) -> Result<Self, crate::plist::Error> {
        let raw: i64 = FromPlist::parse(tokenizer)?;
        // format version 2 is the default value, if no explicit version is set
        match raw {
            3 => Ok(FormatVersion::V3),
            4 => Ok(FormatVersion::V4),
            _ => Err(crate::plist::Error::Parse(format!(
                "unknown format version '{raw}', expected 3 or 4"
            ))),
        }
    }
}

impl FormatVersion {
    fn is_v2(self) -> bool {
        self == FormatVersion::V2
    }

    fn is_v4(self) -> bool {
        self == FormatVersion::V4
    }

    fn codepoint_radix(self) -> u32 {
        match self {
            FormatVersion::V2 => 16,
            FormatVersion::V3 | FormatVersion::V4 => 10,
        }
    }
}

impl FromPlist for RawCustomParameters {
    fn parse(tokenizer: &mut Tokenizer) -> Result<Self, crate::plist::Error> {
        Vec::parse(tokenizer).map(RawCustomParameters)
    }
}

/// Convenience methods for converting `Plist` structs to concrete custom param types
trait PlistParamsExt {
    fn as_codepage_bits(&self) -> Option<BTreeSet<u32>>;
    fn as_unicode_code_ranges(&self) -> Option<BTreeSet<u32>>;
    fn as_fs_type(&self) -> Option<u16>;
    fn as_mapping_values(&self) -> Option<Vec<(OrderedFloat<f64>, OrderedFloat<f64>)>>;
    fn as_axis_location(&self) -> Option<AxisLocation>;
    fn as_axis(&self) -> Option<Axis>;
    fn as_bool(&self) -> Option<bool>;
    fn as_ordered_f64(&self) -> Option<OrderedFloat<f64>>;
    fn as_vec_of_ints(&self) -> Option<Vec<i64>>;
    fn as_vec_of_floats(&self) -> Option<Vec<OrderedFloat<f64>>>;
    fn as_axis_locations(&self) -> Option<Vec<AxisLocation>>;
    fn as_vec_of_string(&self) -> Option<Vec<SmolStr>>;
    fn as_axes(&self) -> Option<Vec<Axis>>;
    fn as_axis_mappings(&self) -> Option<Vec<AxisMapping>>;
    fn as_virtual_master(&self) -> Option<BTreeMap<String, OrderedFloat<f64>>>;
    fn as_gasp_table(&self) -> Option<BTreeMap<i64, i64>>;
    fn as_color_palettes(&self) -> Option<Vec<Vec<Color>>>;
    fn as_reencodings(&self) -> Option<Vec<Reencoding>>;
    fn as_glyph_renames(&self) -> Option<Vec<(SmolStr, SmolStr)>>;
}

impl PlistParamsExt for Plist {
    fn as_bool(&self) -> Option<bool> {
        self.as_i64().map(|val| val == 1)
    }

    fn as_ordered_f64(&self) -> Option<OrderedFloat<f64>> {
        self.as_f64().map(OrderedFloat)
    }

    fn as_vec_of_ints(&self) -> Option<Vec<i64>> {
        // exciting! apparently glyphs (at least sometimes?) serializes
        // this as a vec of strings? (this is true in WghtVar_OS2.glyphs)
        if let Some(thing_that_makes_sense) = self.as_array()?.iter().map(Plist::as_i64).collect() {
            return Some(thing_that_makes_sense);
        }

        self.as_array()?
            .iter()
            .map(|val| val.as_str().and_then(|s| s.parse::<i64>().ok()))
            .collect()
    }

    fn as_vec_of_floats(&self) -> Option<Vec<OrderedFloat<f64>>> {
        // like as_vec_of_ints, tolerate values serialized as strings
        self.as_array()?
            .iter()
            .map(|val| {
                val.as_f64()
                    .or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok()))
                    .map(OrderedFloat)
            })
            .collect()
    }

    fn as_axis_location(&self) -> Option<AxisLocation> {
        let plist = self.as_dict()?;
        let name = plist.get("Axis").and_then(Plist::as_str)?;
        let location = plist.get("Location").and_then(Plist::as_f64)?;
        Some(AxisLocation {
            axis_name: name.into(),
            location: location.into(),
        })
    }

    fn as_axis_locations(&self) -> Option<Vec<AxisLocation>> {
        let array = self.as_array()?;
        array.iter().map(Plist::as_axis_location).collect()
    }

    fn as_vec_of_string(&self) -> Option<Vec<SmolStr>> {
        self.as_array()?
            .iter()
            .map(|plist| plist.as_str().map(SmolStr::from))
            .collect()
    }

    fn as_axis(&self) -> Option<Axis> {
        let plist = self.as_dict()?;
        let name = plist.get("Name").and_then(Plist::as_str)?;
        let tag = plist.get("Tag").and_then(Plist::as_str)?;
        let hidden = plist
            .get("Hidden")
            .or_else(|| plist.get("hidden"))
            .and_then(Plist::as_bool);
        Some(Axis {
            name: name.into(),
            tag: tag.into(),
            hidden,
            names: Vec::new(),
        })
    }

    fn as_axes(&self) -> Option<Vec<Axis>> {
        self.as_array()?.iter().map(Plist::as_axis).collect()
    }

    fn as_mapping_values(&self) -> Option<Vec<(OrderedFloat<f64>, OrderedFloat<f64>)>> {
        let plist = self.as_dict()?;
        plist
            .iter()
            .map(|(key, value)| {
                // our keys are strings, but we want to interpret them as floats:
                let key = key
                    .parse::<f64>()
                    .or_else(|_| key.parse::<i64>().map(|i| i as f64))
                    .ok()?;
                let val = value.as_f64()?;
                Some((key.into(), val.into()))
            })
            .collect()
    }

    fn as_axis_mappings(&self) -> Option<Vec<AxisMapping>> {
        self.as_dict()?
            .iter()
            .map(|(tag, mappings)| {
                let user_to_design = mappings.as_mapping_values()?;
                Some(AxisMapping {
                    tag: tag.to_string(),
                    user_to_design,
                })
            })
            .collect()
    }

    fn as_virtual_master(&self) -> Option<BTreeMap<String, OrderedFloat<f64>>> {
        self.as_array()?
            .iter()
            .map(Plist::as_axis_location)
            .map(|loc| loc.map(|loc| (loc.axis_name, loc.location)))
            .collect()
    }

    fn as_fs_type(&self) -> Option<u16> {
        Some(self.as_vec_of_ints()?.iter().map(|bit| 1 << bit).sum())
    }

    fn as_unicode_code_ranges(&self) -> Option<BTreeSet<u32>> {
        let bits = self.as_vec_of_ints()?;
        Some(bits.iter().map(|bit| *bit as u32).collect())
    }

    fn as_codepage_bits(&self) -> Option<BTreeSet<u32>> {
        // Values can be integers (e.g. 1252), string-encoded integers ("1252"),
        // or "bit N" strings for raw bit positions — matching glyphsLib behaviour.
        // https://github.com/googlefonts/glyphsLib/blob/d42d3b15/Lib/glyphsLib/builder/custom_params.py#L505
        self.as_array()?
            .iter()
            .map(|val| {
                if let Some(n) = val.as_i64() {
                    return codepage_range_bit(n as u32);
                }
                if let Some(s) = val.as_str() {
                    if let Ok(n) = s.parse::<u32>() {
                        return codepage_range_bit(n);
                    }
                    if let Some(rest) = s.strip_prefix("bit ")
                        && let Ok(bit) = rest.parse::<u32>()
                    {
                        return codepage_range_bit(bit);
                    }
                }
                Err(Error::InvalidCodePage(0))
            })
            .collect::<Result<_, _>>()
            .ok()
    }

    fn as_gasp_table(&self) -> Option<BTreeMap<i64, i64>> {
        Some(
            self.as_dict()?
                .iter()
                .filter_map(|(k, v)| k.parse::<i64>().ok().zip(v.as_i64()))
                .collect(),
        )
    }

    fn as_color_palettes(&self) -> Option<Vec<Vec<Color>>> {
        // v4: {palettes = ({colors = (...); name = ...;}, ...); names = {...};}
        // with color components normalized to 0..1
        if let Some(raw_palettes) = self.get("palettes").and_then(Plist::as_array) {
            let mut palettes = Vec::with_capacity(raw_palettes.len());
            for raw_palette in raw_palettes {
                let Some(raw_colors) = raw_palette.get("colors").and_then(Plist::as_array) else {
                    warn!("Color palette without colors, ignored");
                    continue;
                };
                let mut palette = Vec::with_capacity(raw_colors.len());
                for raw_color in raw_colors {
                    let components: Option<Vec<i64>> = raw_color.as_array().and_then(|values| {
                        values
                            .iter()
                            .map(|v| {
                                v.as_f64()
                                    .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as i64)
                            })
                            .collect()
                    });
                    match components.map(|c| Color::from_glyphs_color(&c)) {
                        Some(Ok(color)) => palette.push(color),
                        _ => warn!("Invalid color palette entry, ignored"),
                    }
                }
                palettes.push(palette);
            }
            return Some(palettes);
        }

        let raw_palettes = self.as_array()?;
        let mut palettes = Vec::with_capacity(raw_palettes.len());
        for raw_palette in raw_palettes {
            let Some(raw_palette) = raw_palette.as_array() else {
                warn!("Non-array color palette, ignored");
                continue;
            };

            let mut palette = Vec::with_capacity(raw_palette.len());
            for raw_color in raw_palette {
                let Some(raw_color) = raw_color.as_vec_of_ints() else {
                    warn!("Non-int-array color palette entry, ignored");
                    continue;
                };
                let Ok(color) = Color::from_glyphs_color(&raw_color) else {
                    warn!("Invalid color palette entry, ignored");
                    continue;
                };
                palette.push(color);
            }

            palettes.push(palette);
        }
        Some(palettes)
    }

    fn as_reencodings(&self) -> Option<Vec<Reencoding>> {
        let entries = self.as_array()?;
        Some(
            entries
                .iter()
                .filter_map(|entry| {
                    match entry
                        .as_str()
                        .ok_or_else(|| "should be a string".into())
                        .and_then(Reencoding::from_str)
                    {
                        Ok(reencoding) => Some(reencoding),
                        Err(e) => {
                            warn!("bad 'Reencode Glyphs' entry, ignored: {e}");
                            None
                        }
                    }
                })
                .collect(),
        )
    }

    fn as_glyph_renames(&self) -> Option<Vec<(SmolStr, SmolStr)>> {
        let entries = self.as_array()?;
        Some(
            entries
                .iter()
                .filter_map(|entry| {
                    let pair = entry
                        .as_str()
                        .and_then(|s| s.split_once('='))
                        .map(|(a, b)| (a.trim(), b.trim()))
                        .filter(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('='));
                    if pair.is_none() {
                        warn!("bad 'Rename Glyphs' entry, ignored: {entry:?}");
                    }
                    pair.map(|(a, b)| (a.into(), b.into()))
                })
                .collect(),
        )
    }
}

/// Whether `name` matches `pattern`, where each `*` matches any run of
/// characters, as in Glyphs' glyph-name patterns (`*.ss01`, `*.cv0*`).
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<_> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        // no '*' at all
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// Whether Glyphs aligns the component `component` that is the glyph
/// `glyph`'s only shape; see `Font::realign_components`.
fn lone_component_aligns(glyph: &str, component: &str, category: Option<Category>) -> bool {
    let case_of = |name: &str| {
        name.rsplit_once('.')
            .filter(|(stem, suffix)| !stem.is_empty() && *suffix == "case")
            .map(|(stem, _)| stem.to_string())
    };
    match case_of(glyph) {
        Some(stem) if stem == component || case_of(component).is_some() => true,
        _ => category == Some(Category::Letter),
    }
}

/// Where `component` attaches by anchors to the components placed before
/// it: the anchor it goes on, and its own anchor that goes there, before
/// its transform.
fn attachment(
    component: &Component,
    base: &Layer,
    placed: &HashMap<SmolStr, Point>,
) -> Option<(Point, Point)> {
    let own = |name: &str| {
        base.anchors
            .iter()
            .find(|anchor| anchor.name == name)
            .map(|anchor| anchor.pos)
    };
    if let Some(wanted) = &component.anchor {
        let target = placed.get(wanted)?;
        let stem = wanted
            .rsplit_once('_')
            .map_or(wanted.as_str(), |(stem, _)| stem);
        let pos = own(&format!("_{wanted}")).or_else(|| own(&format!("_{stem}")))?;
        return Some((*target, pos));
    }
    base.anchors.iter().find_map(|anchor| {
        let target = placed.get(anchor.name.strip_prefix('_')?)?;
        Some((*target, anchor.pos))
    })
}

/// What the `*` of a `{prefix}*{suffix}` pattern matches in `name`, if the
/// pattern matches it; never empty.
fn wildcard_stem<'a>(name: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    name.strip_prefix(prefix)?
        .strip_suffix(suffix)
        .filter(|stem| !stem.is_empty())
}

/// Split a 'Replace Feature' or 'Replace Prefix' value, `name; code`, at its
/// first semicolon.
fn split_replacement(value: &str) -> Option<(SmolStr, String)> {
    let (name, code) = value.split_once(';')?;
    let name = name.trim();
    (!name.is_empty()).then(|| (name.into(), code.trim_start().to_string()))
}

/// The long (UFO) names of custom parameters that also have a short name, as
/// registered by glyphsLib:
///     <https://github.com/googlefonts/glyphsLib/blob/edf5ce51fdcd6f9fc8315063845da3a6899761de/Lib/glyphsLib/builder/custom_params.py#L315-L362>
///     <https://github.com/googlefonts/glyphsLib/blob/edf5ce51fdcd6f9fc8315063845da3a6899761de/Lib/glyphsLib/builder/custom_params.py#L366-L417>
///     <https://github.com/googlefonts/glyphsLib/blob/edf5ce51fdcd6f9fc8315063845da3a6899761de/Lib/glyphsLib/builder/custom_params.py#L535-L545>
const LONG_PARAM_NAMES: &[&str] = &[
    "openTypeOS2VendorID",
    "openTypeNameVersion",
    "postscriptIsFixedPitch",
    "openTypeOS2TypoAscender",
    "openTypeOS2TypoDescender",
    "openTypeOS2TypoLineGap",
    "openTypeOS2WinAscent",
    "openTypeOS2WinDescent",
    "openTypeHheaAscender",
    "openTypeHheaDescender",
    "openTypeHheaLineGap",
    "openTypeVheaVertTypoAscender",
    "openTypeVheaVertTypoDescender",
    "openTypeVheaVertTypoLineGap",
    "postscriptUnderlineThickness",
    "postscriptUnderlinePosition",
    "openTypeOS2StrikeoutPosition",
    "openTypeOS2StrikeoutSize",
    "openTypeOS2SubscriptXOffset",
    "openTypeOS2SubscriptXSize",
    "openTypeOS2SubscriptYOffset",
    "openTypeOS2SubscriptYSize",
    "openTypeOS2SuperscriptXOffset",
    "openTypeOS2SuperscriptXSize",
    "openTypeOS2SuperscriptYOffset",
    "openTypeOS2SuperscriptYSize",
    "openTypeOS2Type",
    "openTypeOS2UnicodeRanges",
    "openTypeOS2Panose",
];

impl RawCustomParameters {
    ////convert into the parsed params for a top-level font
    fn to_custom_params(&self) -> Result<CustomParameters, Error> {
        let mut params = CustomParameters::default();
        let mut virtual_masters = Vec::<BTreeMap<String, OrderedFloat<f64>>>::new();
        // Many parameters have a short name and a long (UFO) name, and the short
        // one takes precedence whatever the order, as in glyphsLib:
        //     https://github.com/googlefonts/glyphsLib/blob/edf5ce51fdcd6f9fc8315063845da3a6899761de/Lib/glyphsLib/builder/custom_params.py#L253-L270
        // Reading the long names last lets the first value seen win.
        let (long, others): (Vec<_>, Vec<_>) = self
            .0
            .iter()
            .partition(|param| LONG_PARAM_NAMES.contains(&param.name.as_str()));

        for param in others.into_iter().chain(long) {
            // Silently skip special parameters that were handled elsewhere
            if param.taken() {
                continue;
            }

            let name = &param.name;
            let value = &param.value;
            let disabled = &param.disabled;

            // we need to use a macro here because you can't pass the name of a field to a
            // function.
            macro_rules! add_and_report_issues {
                ($field:ident, $converter:path) => {{ add_and_report_issues!($field, $converter(value)) }};

                ($field:ident, $converter:path, into) => {{ add_and_report_issues!($field, $converter(value).map(Into::into)) }};

                ($field:ident, $value_expr:expr_2021) => {{
                    let value = $value_expr;

                    if value.is_none() {
                        log::warn!("failed to parse param for '{}'", stringify!($field));
                    }
                    // Only set if not already set - glyphsLib uses the first occurrence
                    // for duplicate params, not the last:
                    // <https://github.com/googlefonts/glyphsLib/blob/a5b99adc/Lib/glyphsLib/classes.py#L517-L520>
                    if params.$field.is_none() {
                        params.$field = value;
                    } else {
                        log::warn!(
                            "ignoring duplicate param value for field '{}'",
                            stringify!($field)
                        );
                    }
                }};
            }

            if *disabled == Some(true) {
                log::debug!("skipping disabled custom param '{name}'");
                continue;
            }
            match name.as_str() {
                "Propagate Anchors" => add_and_report_issues!(propagate_anchors, Plist::as_bool),
                "vendorID" | "openTypeOS2VendorID" => {
                    add_and_report_issues!(vendor_id, Plist::as_str, into)
                }
                "versionString" | "openTypeNameVersion" => {
                    add_and_report_issues!(version_string, Plist::as_str, into)
                }
                "Use Typo Metrics" => add_and_report_issues!(use_typo_metrics, Plist::as_bool),
                "Has WWS Names" => add_and_report_issues!(has_wws_names, Plist::as_bool),
                "Export STAT Table" => {
                    add_and_report_issues!(export_stat_table, Plist::as_bool)
                }
                "Elidable STAT Axis Value Name" => match value.as_str() {
                    Some(value) => params.elidable_stat_axis_value_names.push(value.into()),
                    None => {
                        log::warn!("failed to parse param for 'elidable_stat_axis_value_names'")
                    }
                },
                "Style Name as STAT entry" => match value.as_str() {
                    Some(value) => params.style_names_as_stat_entries.push(value.into()),
                    None => log::warn!("failed to parse param for 'style_names_as_stat_entries'"),
                },
                // Glyphs uses short names (e.g. "subscriptXSize") but some fonts use the
                // long UFO names (e.g. "openTypeOS2SubscriptXSize"). Both are accepted.
                // https://github.com/googlefonts/glyphsLib/blob/d42d3b15/Lib/glyphsLib/builder/custom_params.py#L329-L340
                "postscriptIsFixedPitch" | "isFixedPitch" => {
                    add_and_report_issues!(is_fixed_pitch, Plist::as_bool)
                }
                "typoAscender" | "openTypeOS2TypoAscender" => {
                    add_and_report_issues!(typo_ascender, Plist::as_i64)
                }
                "typoDescender" | "openTypeOS2TypoDescender" => {
                    add_and_report_issues!(typo_descender, Plist::as_i64)
                }
                "typoLineGap" | "openTypeOS2TypoLineGap" => {
                    add_and_report_issues!(typo_line_gap, Plist::as_i64)
                }
                "winAscent" | "openTypeOS2WinAscent" => {
                    add_and_report_issues!(win_ascent, Plist::as_i64)
                }
                "winDescent" | "openTypeOS2WinDescent" => {
                    add_and_report_issues!(win_descent, Plist::as_i64)
                }
                "hheaAscender" | "openTypeHheaAscender" => {
                    add_and_report_issues!(hhea_ascender, Plist::as_i64)
                }
                "hheaDescender" | "openTypeHheaDescender" => {
                    add_and_report_issues!(hhea_descender, Plist::as_i64)
                }
                "hheaLineGap" | "openTypeHheaLineGap" => {
                    add_and_report_issues!(hhea_line_gap, Plist::as_i64)
                }
                "vheaVertAscender" | "vheaVertTypoAscender" | "openTypeVheaVertTypoAscender" => {
                    add_and_report_issues!(vhea_ascender, Plist::as_i64)
                }
                "vheaVertDescender" | "vheaVertTypoDescender" | "openTypeVheaVertTypoDescender" => {
                    add_and_report_issues!(vhea_descender, Plist::as_i64)
                }
                "vheaVertLineGap" | "vheaVertTypoLineGap" | "openTypeVheaVertTypoLineGap" => {
                    add_and_report_issues!(vhea_line_gap, Plist::as_i64)
                }
                "underlineThickness" | "postscriptUnderlineThickness" => {
                    add_and_report_issues!(underline_thickness, Plist::as_ordered_f64)
                }
                "underlinePosition" | "postscriptUnderlinePosition" => {
                    add_and_report_issues!(underline_position, Plist::as_ordered_f64)
                }
                // PostScript hinting: like PANOSE, blueScale/blueShift have a
                // short and a long name; the others are long-name only
                // <https://github.com/googlefonts/glyphsLib/blob/050ef62c/Lib/glyphsLib/builder/custom_params.py#L353-L358>
                // <https://github.com/googlefonts/glyphsLib/blob/050ef62c/Lib/glyphsLib/builder/custom_params.py#L420-L462>
                "blueScale" | "postscriptBlueScale" => {
                    add_and_report_issues!(blue_scale, Plist::as_ordered_f64)
                }
                "blueShift" | "postscriptBlueShift" => {
                    add_and_report_issues!(blue_shift, Plist::as_ordered_f64)
                }
                "postscriptBlueFuzz" => add_and_report_issues!(blue_fuzz, Plist::as_ordered_f64),
                "postscriptForceBold" => add_and_report_issues!(force_bold, Plist::as_bool),
                "postscriptFamilyBlues" => {
                    add_and_report_issues!(family_blues, Plist::as_vec_of_floats)
                }
                "postscriptFamilyOtherBlues" => {
                    add_and_report_issues!(family_other_blues, Plist::as_vec_of_floats)
                }
                "postscriptWeightName" => {
                    add_and_report_issues!(postscript_weight_name, Plist::as_str, into)
                }
                "postscriptDefaultWidthX" => {
                    add_and_report_issues!(postscript_default_width_x, Plist::as_ordered_f64)
                }
                "postscriptNominalWidthX" => {
                    add_and_report_issues!(postscript_nominal_width_x, Plist::as_ordered_f64)
                }
                "strikeoutPosition" | "openTypeOS2StrikeoutPosition" => {
                    add_and_report_issues!(strikeout_position, Plist::as_i64)
                }
                "strikeoutSize" | "openTypeOS2StrikeoutSize" => {
                    add_and_report_issues!(strikeout_size, Plist::as_i64)
                }
                "subscriptXOffset" | "openTypeOS2SubscriptXOffset" => {
                    add_and_report_issues!(subscript_x_offset, Plist::as_i64)
                }
                "subscriptXSize" | "openTypeOS2SubscriptXSize" => {
                    add_and_report_issues!(subscript_x_size, Plist::as_i64)
                }
                "subscriptYOffset" | "openTypeOS2SubscriptYOffset" => {
                    add_and_report_issues!(subscript_y_offset, Plist::as_i64)
                }
                "subscriptYSize" | "openTypeOS2SubscriptYSize" => {
                    add_and_report_issues!(subscript_y_size, Plist::as_i64)
                }
                "superscriptXOffset" | "openTypeOS2SuperscriptXOffset" => {
                    add_and_report_issues!(superscript_x_offset, Plist::as_i64)
                }
                "superscriptXSize" | "openTypeOS2SuperscriptXSize" => {
                    add_and_report_issues!(superscript_x_size, Plist::as_i64)
                }
                "superscriptYOffset" | "openTypeOS2SuperscriptYOffset" => {
                    add_and_report_issues!(superscript_y_offset, Plist::as_i64)
                }
                "superscriptYSize" | "openTypeOS2SuperscriptYSize" => {
                    add_and_report_issues!(superscript_y_size, Plist::as_i64)
                }
                "fsType" | "openTypeOS2Type" => add_and_report_issues!(fs_type, Plist::as_fs_type),
                "unicodeRanges" | "openTypeOS2UnicodeRanges" => {
                    add_and_report_issues!(unicode_range_bits, Plist::as_unicode_code_ranges)
                }
                "codePageRanges" => {
                    add_and_report_issues!(codepage_range_bits, Plist::as_codepage_bits)
                }
                // these values are not listed in the glyphs.app UI, but exist
                // in some fonts:
                // https://github.com/googlefonts/fontc/pull/1144#issuecomment-2503134008
                "openTypeHeadLowestRecPPEM" => {
                    add_and_report_issues!(lowest_rec_ppem, Plist::as_i64)
                }
                "openTypeHheaCaretSlopeRun" => {
                    add_and_report_issues!(hhea_caret_slope_run, Plist::as_i64)
                }
                "openTypeHheaCaretSlopeRise" => {
                    add_and_report_issues!(hhea_caret_slope_rise, Plist::as_i64)
                }
                "openTypeHheaCaretOffset" => {
                    add_and_report_issues!(hhea_caret_offset, Plist::as_i64)
                }
                "openTypeVheaCaretSlopeRun" => {
                    add_and_report_issues!(vhea_caret_slope_run, Plist::as_i64)
                }
                "openTypeVheaCaretSlopeRise" => {
                    add_and_report_issues!(vhea_caret_slope_rise, Plist::as_i64)
                }
                "openTypeVheaCaretOffset" => {
                    add_and_report_issues!(vhea_caret_offset, Plist::as_i64)
                }
                "meta Table" => {
                    add_and_report_issues!(meta_table, MetaTableValues::from_plist)
                }
                "Don't use Production Names" => {
                    add_and_report_issues!(dont_use_production_names, Plist::as_bool)
                }
                "compatibleFullName" | "openTypeNameCompatibleFullName" => {
                    add_and_report_issues!(compatible_full_name, Plist::as_str, into)
                }
                "Link Metrics With First Master" => {
                    add_and_report_issues!(link_metrics_with_first_master, Plist::as_bool)
                }
                "Link Metrics With Master" => {
                    add_and_report_issues!(link_metrics_with_master, Plist::as_str, into)
                }
                "openTypeHeadFlags" => {
                    add_and_report_issues!(head_flags, Plist::as_vec_of_ints)
                }
                // these might need to be handled? they're in the same list as
                // the items above:
                // https://github.com/googlefonts/glyphsLib/blob/74c63244fdb/Lib/glyphsLib/builder/custom_params.py#L429
                "openTypeOS2FamilyClass" => {
                    log_once_warn!("unhandled custom param '{name}'")
                }

                "Virtual Master" => match value.as_virtual_master() {
                    Some(val) => virtual_masters.push(val),
                    None => log::warn!("failed to parse virtual master '{value:?}'"),
                },
                "panose" | "openTypeOS2Panose" => {
                    add_and_report_issues!(panose, Plist::as_vec_of_ints)
                }
                "glyphOrder" => add_and_report_issues!(glyph_order, Plist::as_vec_of_string),
                // Glyphs writes this name with either case, and glyphsLib
                // registers a handler for both:
                //     https://github.com/googlefonts/glyphsLib/blob/7819ab5e/Lib/glyphsLib/builder/custom_params.py#L574-L590
                "gasp Table" | "GASP Table" => {
                    add_and_report_issues!(gasp_table, Plist::as_gasp_table)
                }
                "Feature for Feature Variations" => {
                    add_and_report_issues!(feature_for_feature_variations, Plist::as_str, into)
                }
                "Color Palettes" => {
                    add_and_report_issues!(color_palettes, Plist::as_color_palettes)
                }
                "Name Table Entry" => match value
                    .as_str()
                    .ok_or_else(|| "should be a string".into())
                    .and_then(NameTableEntry::from_str)
                {
                    Ok(s) => params.name_table_entries.push(s),
                    Err(e) => log::warn!("bad 'Name Table Entry': {e}"),
                },
                "Reencode Glyphs" => {
                    add_and_report_issues!(reencode_glyphs, Plist::as_reencodings)
                }
                // Glyphs applies every copy of these, so a source can split
                // one instance's renames or removals across several
                "Rename Glyphs" => match value.as_glyph_renames() {
                    Some(renames) => params
                        .rename_glyphs
                        .get_or_insert_with(Vec::new)
                        .extend(renames),
                    None => log::warn!("bad 'Rename Glyphs', ignored: {value:?}"),
                },
                "Remove Glyphs" => match value.as_vec_of_string() {
                    Some(names) => params.remove_glyphs.extend(names),
                    None => log::warn!("bad 'Remove Glyphs', ignored: {value:?}"),
                },
                "Decompose Glyphs" => match value.as_vec_of_string() {
                    Some(names) => params.decompose_glyphs.extend(names),
                    None => log::warn!("bad 'Decompose Glyphs', ignored: {value:?}"),
                },
                "Keep Transformed Components" => {
                    add_and_report_issues!(keep_transformed_components, Plist::as_bool)
                }
                // a list of tags, or (as glyphsLib also reads it) one tag
                "Remove Features" => match value
                    .as_str()
                    .map(|tag| vec![SmolStr::from(tag)])
                    .or_else(|| value.as_vec_of_string())
                {
                    Some(tags) => params.remove_features.extend(tags),
                    None => log::warn!("bad 'Remove Features', ignored: {value:?}"),
                },
                "Replace Feature" => match value.as_str().and_then(split_replacement) {
                    Some(replacement) => params.replace_feature.push(replacement),
                    None => log::warn!("bad 'Replace Feature', ignored: {value:?}"),
                },
                "Export COLR Table" => add_and_report_issues!(export_colr_table, Plist::as_bool),
                "Color Layers to COLR" => {
                    add_and_report_issues!(color_layers_to_colr, Plist::as_bool)
                }
                "Export SVG Table" => add_and_report_issues!(export_svg_table, Plist::as_bool),
                "Color Layers to SVG" => {
                    add_and_report_issues!(color_layers_to_svg, Plist::as_bool)
                }
                "Color Palette for SVG" => {
                    add_and_report_issues!(color_palette_for_svg, Plist::as_i64)
                }
                "Color Palette for CPAL" => {
                    add_and_report_issues!(color_palette_for_cpal, Plist::as_i64)
                }
                "Replace Prefix" => match value.as_str().and_then(split_replacement) {
                    Some(replacement) => params.replace_prefix.push(replacement),
                    None => log::warn!("bad 'Replace Prefix', ignored: {value:?}"),
                },
                _ => log_once_warn!("unknown custom parameter '{name}'"),
            }
        }
        params.virtual_masters = Some(virtual_masters).filter(|x| !x.is_empty());
        Ok(params)
    }

    fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|val| val.name == name)
    }

    /// Consume and return the first (non-disabled) parameter with the given name, if any.
    ///
    /// This is for parameters that are handled elsewhere before `to_custom_params` and
    /// shouldn't be stored in CustomParameters.
    fn take(&mut self, name: &str) -> Option<Plist> {
        let pos = self
            .0
            .iter()
            .position(|val| val.name == name && val.disabled != Some(true))?;

        // Replace with a sentinel value rather than removing it from the Vec to avoid
        // the overhead of shifting elements. This is skipped during `to_custom_params`
        let taken = std::mem::take(&mut self.0[pos]);

        Some(taken.value)
    }

    fn take_string(&mut self, name: &str) -> Option<String> {
        self.take(name)
            .and_then(|p| p.as_str().map(|s| s.to_owned()))
    }

    fn take_axes(&mut self) -> Option<Vec<Axis>> {
        self.take("Axes").and_then(|p| p.as_axes())
    }

    /// Read the "Axes" parameter without consuming it.
    fn peek_axes(&self) -> Option<Vec<Axis>> {
        self.0
            .iter()
            .find(|val| val.name == "Axes" && val.disabled != Some(true))
            .and_then(|val| val.value.as_axes())
    }

    fn take_axis_mappings(&mut self) -> Option<Vec<AxisMapping>> {
        self.take("Axis Mappings")
            .and_then(|p| p.as_axis_mappings())
    }

    fn take_axis_locations(&mut self) -> Option<Vec<AxisLocation>> {
        self.take("Axis Location")
            .and_then(|p| p.as_axis_locations())
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub struct AxisLocation {
    axis_name: String,
    location: OrderedFloat<f64>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub struct AxisMapping {
    //TODO this should really be a `Tag`?
    tag: String,
    user_to_design: Vec<(OrderedFloat<f64>, OrderedFloat<f64>)>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash, FromPlist)]
struct RawMetric {
    // So named to let FromPlist populate it from a field called "type"
    type_: String,
    /// Set instead of `type_` for a metric the designer added, which Glyphs
    /// identifies by name alone (e.g. "DA descender 1").
    name: String,
}

impl RawMetric {
    /// What to key this metric by: its type if it has one, else its name.
    ///
    /// A designer-defined metric has no type, so keying on the type alone
    /// collapses every one of them onto the empty string and loses all but
    /// the first one's alignment zone.
    fn key(&self) -> String {
        if self.type_.is_empty() {
            self.name.clone()
        } else {
            self.type_.clone()
        }
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Hash, FromPlist)]
struct RawName {
    key: String,
    value: Option<String>,
    values: Vec<RawNameValue>,
}

#[derive(Clone, Debug, PartialEq, Hash, Default)]
pub struct NameTableEntry {
    pub name_id: u16,
    pub platform_id: u16,
    pub encoding_id: u16,
    pub lang_id: u16,
    pub value: String,
}

fn parse_maybe_hex_int(s: &str) -> Result<u16, ParseIntError> {
    match s.strip_prefix("0x") {
        Some(hex) => u16::from_str_radix(hex, 16),
        None => s.parse(),
    }
}

impl FromStr for NameTableEntry {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // format like: "4 3 1 1028; 粉圓 Regular";

        let Some((head, tail)) = s.split_once(';') else {
            return Err(format!("expected ';', found '{s}'"));
        };
        let mut iter = head.split(" ").flat_map(parse_maybe_hex_int);
        let value = tail.trim().into();
        match (iter.next(), iter.next(), iter.next(), iter.next()) {
            (Some(name_id), None | Some(3), None, None) => Ok(NameTableEntry {
                name_id,
                platform_id: 3,
                encoding_id: 1,
                lang_id: 0x409,
                value,
            }),
            // "If only platformID is specified as 1, then both encID and langID
            // will be assumed as 0 (Mac Roman, and Mac English)."
            // (https://glyphsapp.com/media/pages/learn/3ec528a11c-1634835554/glyphs-3-handbook.pdf)
            (Some(name_id), Some(1), None, None) => Ok(NameTableEntry {
                name_id,
                platform_id: 1,
                encoding_id: 0,
                lang_id: 0,
                value,
            }),
            (Some(name_id), Some(platform_id), Some(encoding_id), None) => Ok(NameTableEntry {
                name_id,
                platform_id,
                encoding_id,
                lang_id: 0,
                value,
            }),

            (Some(a), Some(b), Some(c), Some(d)) => Ok(NameTableEntry {
                name_id: a,
                platform_id: b,
                encoding_id: c,
                lang_id: d,
                value,
            }),
            _ => Err(format!("expected four numerical ids, found '{s}'")),
        }
    }
}

/// Compute a priority score for a language code when selecting default names.
///
/// Lower scores have higher priority.
/// Priority order: dflt > default > ENG > others (by insertion order)
fn default_language_score(lang: &str, index: usize, scale: i32) -> i32 {
    match lang {
        "dflt" => -scale * 3 - index as i32,
        "default" => -scale * 2 - index as i32,
        "ENG" => -scale - index as i32,
        _ => index as i32,
    }
}

impl RawName {
    fn is_empty(&self) -> bool {
        self.value.is_none() && self.values.is_empty()
    }

    fn get_value(&self) -> Option<&str> {
        if let Some(value) = &self.value {
            return Some(value.as_str());
        }

        // This is a localized (multivalued) name. Pick a winner.
        // See <https://github.com/googlefonts/fontc/issues/1011>
        // In order of preference: dflt, default, ENG, whatever is first
        // <https://github.com/googlefonts/glyphsLib/blob/1cb4fc5ae2cf385df95d2b7768e7ab4eb60a5ac3/Lib/glyphsLib/classes.py#L3155-L3161>
        // If the same name is defined repeatedly, e.g. dflt has 2 values, pick the last occurrence.

        let scale = self.values.len() as i32;
        self.values
            .iter()
            .enumerate()
            .map(|(i, raw)| {
                (
                    default_language_score(raw.language.as_str(), i, scale),
                    raw.value.as_str(),
                )
            })
            .min()
            .map(|(_, raw)| raw)
    }

    fn localized_values(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|raw| (raw.language.as_str(), raw.value.as_str()))
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Hash, FromPlist)]
struct RawNameValue {
    language: String,
    value: String,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Hash, FromPlist)]
struct RawFeature {
    automatic: Option<i64>,
    disabled: Option<i64>,
    name: Option<String>,
    tag: Option<String>,
    notes: Option<String>,
    code: String,
    /// v4 packages store the code in `features/{file}`
    file: Option<String>,
    labels: Vec<RawNameValue>,

    #[fromplist(ignore)]
    other_stuff: BTreeMap<String, Plist>,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Hash, FromPlist)]
pub struct Axis {
    #[fromplist(alt_name = "Name")]
    pub name: String,
    #[fromplist(alt_name = "Tag")]
    pub tag: String,
    pub hidden: Option<bool>,
    /// The localized names of the axis (v4), consumed while loading to
    /// provide `name` when the file doesn't
    names: Vec<RawNameValue>,
}

fn axis(name: &str, tag: &str) -> Axis {
    Axis {
        name: name.into(),
        tag: tag.into(),
        hidden: None,
        names: Vec::new(),
    }
}

/// The axes glyphsLib's `GSFont` starts life with, before any source says otherwise.
///
/// <https://github.com/googlefonts/glyphsLib/blob/v6.13.1/Lib/glyphsLib/classes.py#L4549>
fn default_axis_pair() -> Vec<Axis> {
    vec![axis("Weight", "wght"), axis("Width", "wdth")]
}

/// The axes glyphsLib considers when a font has no "Axes" custom parameter.
///
/// Note the third one: a Glyphs 2 master's `customValue` lands here even though the
/// font never named a Custom axis.
/// <https://github.com/googlefonts/glyphsLib/blob/v6.13.1/Lib/glyphsLib/builder/axes.py#L569-L572>
fn default_axis_definitions() -> Vec<Axis> {
    let mut axes = default_axis_pair();
    axes.push(axis("Custom", "XXXX"));
    axes
}

#[derive(Default, Clone, Debug, PartialEq, FromPlist)]
struct RawGlyph {
    layers: Vec<RawLayer>,
    glyphname: SmolStr,
    export: Option<bool>,
    #[fromplist(alt_name = "leftKerningGroup")]
    kern_left: Option<SmolStr>,
    #[fromplist(alt_name = "rightKerningGroup")]
    kern_right: Option<SmolStr>,
    unicode: Option<RawCodepoints>,
    category: Option<SmolStr>,
    sub_category: Option<SmolStr>,
    // glyphs 3 only; we have no use for it except FEA glyph predicates
    case: Option<SmolStr>,
    #[fromplist(alt_name = "production")]
    production_name: Option<SmolStr>,
    parts_settings: Vec<RawPartSetting>,
    /// v4 Smart Glyph axes, which we don't support
    axes: Vec<Plist>,
    #[fromplist(ignore)]
    other_stuff: BTreeMap<String, Plist>,
}

/// A glyph's codepoints as written, comma-separated, e.g. "1619,1764"
///
/// Glyphs has a wide variety of unicode definitions: a single unquoted value
/// (`unicode = 0041;`), a quoted list (`unicode = "2044,200D";`) or a list in
/// parentheses (`unicode = (1619,1764);`), on one line or spread over several.
/// We keep the digits as text because their radix depends on the format version.
#[derive(Default, Clone, Debug, PartialEq)]
struct RawCodepoints(String);

impl FromPlist for RawCodepoints {
    fn parse(tokenizer: &mut Tokenizer) -> Result<Self, crate::plist::Error> {
        if matches!(tokenizer.peek(), Ok(Token::OpenParen)) {
            let values: Vec<String> = tokenizer.parse()?;
            return Ok(RawCodepoints(values.join(",")));
        }
        tokenizer.parse().map(RawCodepoints)
    }
}

#[derive(Default, Clone, Debug, PartialEq, FromPlist)]
struct RawPartSetting {
    name: SmolStr,
    bottom_name: Option<SmolStr>,
    bottom_value: i64,
    top_name: Option<SmolStr>,
    top_value: i64,
}

#[derive(Default, Clone, Debug, PartialEq, FromPlist)]
struct RawLayer {
    name: String,
    layer_id: String,
    /// v4: inactive layers are not exported
    active: Option<bool>,
    associated_master_id: Option<String>,
    width: Option<OrderedFloat<f64>>,
    vert_width: Option<OrderedFloat<f64>>,
    vert_origin: Option<OrderedFloat<f64>>,
    shapes: Vec<RawShape>,
    paths: Vec<Path>,
    components: Vec<Component>,
    anchors: Vec<RawAnchor>,
    hints: Vec<RawHint>,
    #[fromplist(alt_name = "attr")]
    attributes: LayerAttributes,
    // if this layer is part of a smart component; values should be 1 or 2
    // (this is validated when we convert to Layer)
    part_selection: BTreeMap<SmolStr, i64>,
    // glyphs2 only?
    user_data: LayerUserData,
    #[fromplist(ignore)]
    other_stuff: BTreeMap<String, Plist>,
}

#[derive(Default, Clone, Debug, PartialEq, FromPlist)]
struct LayerUserData {
    #[fromplist(alt_name = "PartSelection")]
    part_selection: BTreeMap<SmolStr, i64>,
}

impl RawLayer {
    /// Return true if the layer is a draft that is not meant to be compiled.
    ///
    /// The presence of an associated master indicates this is not a simple 'master' instance.
    /// Without 'attributes' that specify whether it's a special intermediate, alternate or
    /// color layer, we can assume the non-master layer is a draft.
    fn is_draft(&self) -> bool {
        self.associated_master_id.is_some()
            && self.attributes == Default::default()
            && self.part_selection.is_empty() // v3
            && self.user_data.part_selection.is_empty() // v2
    }

    /// Glyphs uses the concept of 'bracket layers' to represent GSUB feature variations.
    ///
    /// See <https://glyphsapp.com/learn/switching-shapes#g-1-alternate-layers-bracket-layers>
    /// for more information.
    fn is_bracket_layer(&self, format_version: FormatVersion) -> bool {
        // can't be a bracket without an associated_master_id
        //https://github.com/googlefonts/glyphsLib/blob/c4db6b981d57/Lib/glyphsLib/builder/builders.py#L270
        self.associated_master_id.is_some()
            && self.associated_master_id.as_ref() != Some(&self.layer_id)
            //https://github.com/googlefonts/glyphsLib/blob/c4db6b981d5/Lib/glyphsLib/classes.py#L3942
            && match format_version {
                FormatVersion::V2 => AxisRule::from_layer_name(&self.name).is_some(),
                FormatVersion::V3 | FormatVersion::V4 => !self.attributes.axis_rules.is_empty(),
            }
    }

    /// Return true if any of the layer's axis rules has a min or max bound.
    fn has_bounded_axis_rules(&self) -> bool {
        self.attributes
            .axis_rules
            .iter()
            .any(|rule| rule.min.is_some() || rule.max.is_some())
    }

    /// Return true if this is a v3 alternate layer whose axis rules are all
    /// blank, i.e. no bounds on any axis (`[]` in the Glyphs UI).
    ///
    /// Only plain alternates count: not ones that are also brace, color or
    /// smart component layers.
    fn is_blank_alternate(&self) -> bool {
        self.is_bracket_layer(FormatVersion::V3)
            && !self.has_bounded_axis_rules()
            && self.attributes
                == LayerAttributes {
                    axis_rules: self.attributes.axis_rules.clone(),
                    ..Default::default()
                }
            && self.part_selection.is_empty()
    }

    fn v2_to_v3_attributes(&mut self) {
        // In Glyphs v2, 'brace' or intermediate layer coordinates are stored in the
        // layer name as comma-separated values inside braces
        let mut brace_coordinates = Vec::new();
        if let (Some(start), Some(end)) = (self.name.find('{'), self.name.find('}')) {
            let mut tokenizer = Tokenizer::new(&self.name[start..=end]);
            // we don't want this to fail, technically '{foobar}' is valid inside a
            // layer name which is not meant to specify intermediate coordinates.
            // Typos are also possible. Perhaps we should warn?
            brace_coordinates = tokenizer
                .parse_delimited_vec(VecDelimiters::CSV_IN_BRACES)
                .unwrap_or_default();
        }
        if !brace_coordinates.is_empty() {
            self.attributes.coordinates = brace_coordinates;
        }
        // TODO: handle 'bracket' layers and other attributes
    }
}

/// Represents a path OR a component
///
/// <https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv3.md#differences-between-version-2>
#[derive(Default, Clone, Debug, PartialEq, FromPlist)]
struct RawShape {
    // TODO: add numerous unsupported attributes

    // When I'm a path
    closed: Option<bool>,
    nodes: Vec<RawNode>,

    // When I'm a component I specifically want all my attributes to end up in other_stuff
    // My Component'ness can be detected by presence of a ref (Glyphs3) or name(Glyphs2) attribute
    // ref is reserved so take advantage of alt names
    #[fromplist(alt_name = "ref", alt_name = "name")]
    glyph_name: Option<SmolStr>,
    // if this is a reference to a smart component, this is the location in the
    // mini designspace of the component instance (user coords).
    piece: BTreeMap<SmolStr, f64>,

    // for components, an optional name to rename an anchor
    // on the target glyph during anchor propagation
    anchor: Option<SmolStr>,
    // for components, -1 when automatic alignment is off
    alignment: Option<i64>,
    transform: Option<String>, // v2
    pos: Vec<f64>,             // v3
    angle: Option<f64>,        // v3
    scale: Vec<f64>,           // v3
    /// Horizontal and vertical slant, in degrees (v3)
    slant: Vec<f64>,
    /// Whether a component passes its anchors on to the composite (v4)
    traverse_anchors: Option<bool>,

    // When I'm an image (v4)
    image_path: Option<String>,
    #[fromplist(key = "imageURL")]
    image_url: Option<String>,

    // When I'm a shape group (v4); the shapes in the group are siblings of
    // this entry that name it in their `attr.group`.
    group_id: Option<SmolStr>,

    #[fromplist(alt_name = "attr")]
    attributes: RawShapeAttributes,
}

/// The attributes of a shape as written in the file.
///
/// Colors are kept raw because their encoding depends on the format version:
/// 0-255 integers up to v3, 0-1 floats in v4.
#[derive(Clone, Default, Debug, PartialEq, FromPlist)]
struct RawShapeAttributes {
    gradient: Option<RawGradient>,
    fill_color: Option<RawColor>,
    /// v4: hidden shapes
    hidden: Option<bool>,
    /// v4: 0 = none, 1 = subtract, 2 = intersect
    mask: Option<i64>,
    /// v4
    opacity: Option<f64>,
    /// v4
    compositing: Option<String>,
    // Glyphs 3+: a path drawn with a stroke. Plist, not numbers: Glyphs
    // writes the same key quoted and bare (`lineCapStart = "1";` and `= 1;`
    // in one file).
    stroke_width: Option<Plist>,
    stroke_height: Option<Plist>,
    stroke_pos: Option<Plist>,
    line_cap_start: Option<Plist>,
    line_cap_end: Option<Plist>,
    fill: Option<Plist>,
}

#[derive(Clone, Default, Debug, PartialEq, FromPlist)]
struct RawGradient {
    start: Vec<OrderedFloat<f64>>,
    end: Vec<OrderedFloat<f64>>,
    colors: Vec<RawColorStop>,
    #[fromplist(key = "type")]
    style: String,
    // v4 additions. A radial gradient's 'angle' is left unread: Glyphs 4's
    // own export ignores it.
    extend: Option<String>,
    start_radius: Option<f64>,
    end_radius: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
enum RawColor {
    /// Gray + alpha, RGBA or CMYK + alpha
    Components(Vec<f64>),
    /// `("p", index, alpha)`, a reference into the `Color Palettes` parameter
    PaletteRef,
}

#[derive(Clone, Debug, PartialEq)]
struct RawColorStop {
    color: RawColor,
    stop_offset: f64,
}

impl FromPlist for RawColor {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        let values: Vec<Plist> = tokenizer.parse()?;
        if values.first().and_then(Plist::as_str) == Some("p") {
            return Ok(RawColor::PaletteRef);
        }
        values
            .iter()
            .map(|v| v.as_f64().ok_or(crate::plist::Error::ExpectedNumber))
            .collect::<Result<_, _>>()
            .map(RawColor::Components)
    }
}

impl FromPlist for RawColorStop {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        tokenizer.eat(b'(')?;
        let color = RawColor::parse(tokenizer)?;
        tokenizer.eat(b',')?;
        let stop_offset = tokenizer.parse::<f64>()?;
        // v4 writes a trailing comma in multi-line arrays
        let _ = tokenizer.eat(b',');
        tokenizer.eat(b')')?;
        Ok(RawColorStop { color, stop_offset })
    }
}

impl RawColor {
    fn cook(&self, format_version: FormatVersion) -> Result<Color, String> {
        let RawColor::Components(values) = self else {
            return Err(
                "palette color references ('p', index, alpha) in shape colors are not supported"
                    .into(),
            );
        };
        let values = values
            .iter()
            .map(|v| {
                if format_version.is_v4() {
                    // v4 normalizes color components to 0..1
                    (v.clamp(0.0, 1.0) * 255.0).round() as i64
                } else {
                    *v as i64
                }
            })
            .collect::<Vec<_>>();
        Color::from_glyphs_color(&values).map_err(|e| format!("bad color: {e}"))
    }
}

impl RawGradient {
    fn cook(&self, format_version: FormatVersion) -> Result<Gradient, String> {
        if let Some(extend) = self.extend.as_deref().filter(|e| *e != "pad") {
            return Err(format!("gradient extend mode '{extend}' is not supported"));
        }
        let (start_radius, end_radius) = match self.style.as_str() {
            // Glyphs 4 saves a v3 'circle' gradient as a radial one whose
            // radius is explicit
            "radial" => {
                // Glyphs 4 always writes endRadius; without one it exports a
                // meaningless 65535 unit radius
                let end = self
                    .end_radius
                    .ok_or("radial gradients without endRadius are not supported")?;
                let start = self.start_radius.unwrap_or_default();
                if start < 0.0 || end < 0.0 {
                    return Err(format!(
                        "radial gradient radii must not be negative, got {start} and {end}"
                    ));
                }
                (Some(start.into()), Some(end.into()))
            }
            "conic" => return Err("conic gradients are not supported".into()),
            _ => (None, None),
        };
        Ok(Gradient {
            start: self.start.clone(),
            end: self.end.clone(),
            colors: self
                .colors
                .iter()
                .map(|stop| {
                    Ok(ColorStop {
                        color: stop.color.cook(format_version)?,
                        stop_offset: stop.stop_offset.into(),
                    })
                })
                .collect::<Result<_, String>>()?,
            style: self.style.clone(),
            start_radius,
            end_radius,
        })
    }
}

impl RawShapeAttributes {
    fn cook(&self, format_version: FormatVersion) -> Result<ShapeAttributes, String> {
        Ok(ShapeAttributes {
            gradient: self
                .gradient
                .as_ref()
                .map(|g| g.cook(format_version))
                .transpose()?,
            fill_color: self
                .fill_color
                .as_ref()
                .map(|c| c.cook(format_version))
                .transpose()?,
            stroke: self.stroke()?,
        })
    }

    fn stroke(&self) -> Result<Option<PathStroke>, String> {
        if self.stroke_width.is_none() && self.stroke_height.is_none() {
            return Ok(None);
        }
        let number = |key: &str, value: &Option<Plist>| {
            value
                .as_ref()
                .map(|v| {
                    v.as_f64()
                        .map(OrderedFloat)
                        .ok_or_else(|| format!("{key} {v:?} is not a number"))
                })
                .transpose()
        };
        Ok(Some(PathStroke {
            width: number("strokeWidth", &self.stroke_width)?,
            height: number("strokeHeight", &self.stroke_height)?,
            position: number("strokePos", &self.stroke_pos)?,
            line_cap_start: number("lineCapStart", &self.line_cap_start)?,
            line_cap_end: number("lineCapEnd", &self.line_cap_end)?,
            fill: number("fill", &self.fill)?.is_some_and(|f| f.0 != 0.0),
        }))
    }
}

/// A node as written in the file, before its type token is interpreted.
#[derive(Clone, Debug, PartialEq)]
struct RawNode {
    pt: Point,
    token: SmolStr,
    /// v4 node attributes; v3 node userData
    attrs: Option<Plist>,
}

impl FromPlist for RawNode {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        match tokenizer.lex()? {
            // Glyphs 2: "x y TYPE [SMOOTH] {userData}"
            Token::Atom(value) | Token::String(Cow::Borrowed(value)) => {
                RawNode::from_v2_string(value)
            }
            Token::String(Cow::Owned(value)) => RawNode::from_v2_string(&value),
            // Glyphs 3+: (x,y,type) or (x,y,type,{attrs})
            Token::OpenParen => {
                let x: f64 = tokenizer.parse()?;
                tokenizer.eat(b',')?;
                let y: f64 = tokenizer.parse()?;
                tokenizer.eat(b',')?;
                let token: SmolStr = tokenizer.parse()?;
                let mut attrs = None;
                let mut closed = false;
                if tokenizer.eat(b',').is_ok() {
                    // a trailing comma, or node attributes (maybe followed by one)
                    closed = tokenizer.eat(b')').is_ok();
                    if !closed {
                        attrs = Some(tokenizer.parse::<Plist>()?);
                        let _ = tokenizer.eat(b',');
                    }
                }
                if !closed {
                    tokenizer.eat(b')')?;
                }
                Ok(RawNode {
                    pt: Point::new(x, y),
                    token,
                    attrs,
                })
            }
            _ => Err(crate::plist::Error::ExpectedString),
        }
    }
}

impl RawNode {
    fn from_v2_string(value: &str) -> Result<Self, crate::plist::Error> {
        let bad = || crate::plist::Error::Parse(format!("bad node '{value}'"));
        let mut spl = value.splitn(3, ' ');
        let x = spl.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let y = spl.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let mut token = spl.next().ok_or_else(bad)?;
        // drop the userData dict, we don't use it for compilation
        if token.contains('{') {
            token = token.split('{').next().unwrap().trim_end();
        }
        Ok(RawNode {
            pt: Point::new(x, y),
            token: token.into(),
            attrs: None,
        })
    }

    fn has_hoi(&self) -> bool {
        self.attrs.as_ref().and_then(|a| a.get("hoi")).is_some()
    }
}

/// How a node token says a node should be drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
struct NodeSpec {
    node_type: NodeType,
    /// v4 `t` connection: Glyphs keeps the node at its G2 position between
    /// its neighboring handles, see [`harmonize`]
    tangent: bool,
}

/// Interpret a node type token.
///
/// Glyphs 3 and 4 tokens are a type character (`l c q o`, plus in v4 the
/// uncompilable `m u h r`) followed by modifiers: `s` smooth or `t` tangent
/// (on-curves only), `R`/`C` orientation and `X` lock, the last two being
/// editor-only. Glyphs 2 tokens are words like `CURVE SMOOTH`.
///
/// `starts_open_path` allows `m`, which fontc already draws for the first
/// node of an open path.
fn parse_node_token(token: &str, starts_open_path: bool) -> Result<NodeSpec, String> {
    if let Ok(node_type) = NodeType::from_str(token) {
        return Ok(NodeSpec {
            node_type,
            tangent: false,
        });
    }
    let mut chars = token.chars();
    let base = match chars.next() {
        Some('l') => NodeType::Line,
        Some('c') => NodeType::Curve,
        Some('q') => NodeType::QCurve,
        Some('o') => NodeType::OffCurve,
        Some('m') if starts_open_path => NodeType::Line,
        Some(kind @ ('m' | 'u' | 'h' | 'r')) => {
            let what = match kind {
                'm' => "a move that does not start an open path",
                'u' => "a quartic curve",
                'h' => "a Hobby curve",
                _ => "a Raph Levien spiral",
            };
            return Err(format!(
                "node type '{token}' is {what}, which fontc cannot compile"
            ));
        }
        _ => return Err(format!("unknown node type '{token}'")),
    };
    let mut smooth = false;
    let mut tangent = false;
    for modifier in chars {
        match modifier {
            's' if base != NodeType::OffCurve => smooth = true,
            't' if base != NodeType::OffCurve => tangent = true,
            // orientation and lock only matter to the editor
            'R' | 'C' | 'X' => (),
            _ => return Err(format!("unknown node type '{token}'")),
        }
    }
    if smooth && tangent {
        return Err(format!("unknown node type '{token}'"));
    }
    let node_type = match (base, smooth || tangent) {
        (NodeType::Line, true) => NodeType::LineSmooth,
        (NodeType::Curve, true) => NodeType::CurveSmooth,
        (NodeType::QCurve, true) => NodeType::QCurveSmooth,
        (base, _) => base,
    };
    Ok(NodeSpec { node_type, tangent })
}

/// Move a tangent (`t`) node to the position Glyphs draws and exports it at.
///
/// Glyphs 4 keeps a tangent node between two cubic segments at its G2
/// (curvature-continuous) position on the line between its neighboring
/// handles, and leaves the stored coordinate as the designer placed it. The
/// curvatures on either side match when `h1 / t² = h2 / (1 - t)²`, where `t`
/// is the node's fraction of the way from the incoming handle to the outgoing
/// one and `h1`/`h2` are the distances of the outer handles from that line.
///
/// Anywhere else (a line on either side, or handles that are all collinear)
/// there is nothing to harmonize and the stored coordinate is kept.
fn harmonize(nodes: &mut [Node], idx: usize, closed: bool) -> bool {
    let n = nodes.len();
    let at = |offset: isize| -> Option<&Node> {
        let i = idx as isize + offset;
        if closed {
            Some(&nodes[i.rem_euclid(n as isize) as usize])
        } else if (0..n as isize).contains(&i) {
            Some(&nodes[i as usize])
        } else {
            None
        }
    };
    let (Some(a1), Some(a2), Some(b1), Some(b2)) = (at(-2), at(-1), at(1), at(2)) else {
        return false;
    };
    if n < 5
        || ![a1, a2, b1, b2]
            .iter()
            .all(|node| node.node_type == NodeType::OffCurve)
    {
        return false;
    }
    let (a1, a2, b1, b2) = (a1.pt, a2.pt, b1.pt, b2.pt);
    let line = b1 - a2;
    let len = line.hypot();
    if len == 0.0 {
        return false;
    }
    let h1 = line.cross(a1 - a2).abs() / len;
    let h2 = line.cross(b2 - a2).abs() / len;
    if h1 + h2 == 0.0 {
        return false;
    }
    let t = h1.sqrt() / (h1.sqrt() + h2.sqrt());
    nodes[idx].pt = a2 + line * t;
    true
}

/// <https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv3.md#spec-glyphs-3-path>
#[derive(Default, Clone, Debug, PartialEq, Eq, Hash, FromPlist)]
pub struct Path {
    pub closed: bool,
    pub nodes: Vec<Node>,
    pub attributes: ShapeAttributes,
}

/// <https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv3.md#spec-glyphs-3-component>
#[derive(Default, Clone, Debug, FromPlist)]
pub struct Component {
    /// The glyph this component references
    pub name: SmolStr,
    /// meh
    pub transform: Affine,
    /// An alternative anchor name used during anchor propagation
    ///
    /// For instance, if an acute accent is a component of a ligature glyph,
    /// we might rename its 'top' anchor to 'top_2'
    pub anchor: Option<SmolStr>,
    /// For smart components, the location in the mini designspace of the instance.
    ///
    /// Keys should reference the axes in the component, with the value being
    /// a position in user coords.
    #[fromplist(alt_name = "piece")]
    pub smart_component_values: BTreeMap<SmolStr, f64>,
    pub attributes: ShapeAttributes,
    /// The component's `alignment` in the source: `-1` turns Glyphs'
    /// automatic alignment off for it; otherwise Glyphs decides (see
    /// `Font::realign_components`).
    pub alignment: Option<i64>,
}

impl PartialEq for Component {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && Into::<AffineForEqAndHash>::into(self.transform) == other.transform.into()
    }
}

impl Eq for Component {}

impl Hash for Component {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        Into::<AffineForEqAndHash>::into(self.transform).hash(state);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub pt: Point,
    pub node_type: NodeType,
}

impl Node {
    pub fn is_on_curve(&self) -> bool {
        !matches!(self.node_type, NodeType::OffCurve)
    }
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        Into::<PointForEqAndHash>::into(self.pt) == other.pt.into()
            && self.node_type == other.node_type
    }
}

impl Eq for Node {}

impl Hash for Node {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        PointForEqAndHash::new(self.pt).hash(state);
        self.node_type.hash(state);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeType {
    Line,
    LineSmooth,
    OffCurve,
    Curve,
    CurveSmooth,
    QCurve,
    QCurveSmooth,
}

#[derive(Default, Clone, Debug, PartialEq, FromPlist)]
struct RawAnchor {
    name: SmolStr,
    pos: Option<Point>,       // v3
    position: Option<String>, // v2
}

#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    pub name: SmolStr,
    pub pos: Point,
}

impl Hash for Anchor {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        PointForEqAndHash::new(self.pos).hash(state);
    }
}

#[derive(Clone, Debug, PartialEq, Hash)]
pub struct FontMaster {
    pub id: String,
    pub name: String,
    pub axes_values: Vec<OrderedFloat<f64>>,
    metric_values: BTreeMap<String, MetricValue>,
    /// This master's alignment zones as (position, size), sorted.
    alignment_zones: Vec<(OrderedFloat<f64>, OrderedFloat<f64>)>,
    pub number_values: BTreeMap<SmolStr, OrderedFloat<f64>>,
    pub custom_parameters: CustomParameters,
    pub user_data: BTreeMap<SmolStr, Plist>,
    pub metrics_source_id: Option<String>,
    /// Horizontal stem widths, in the source's order (not sorted).
    pub horizontal_stems: Vec<OrderedFloat<f64>>,
    /// Vertical stem widths, in the source's order (not sorted).
    pub vertical_stems: Vec<OrderedFloat<f64>>,
}

impl FontMaster {
    fn read_metric(&self, metric_name: &str) -> Option<f64> {
        self.metric_values
            .get(metric_name)
            .map(|metric| metric.pos.into_inner())
    }

    pub fn ascender(&self) -> Option<f64> {
        self.read_metric("ascender")
    }

    pub fn descender(&self) -> Option<f64> {
        self.read_metric("descender")
    }

    pub fn x_height(&self) -> Option<f64> {
        self.read_metric("x-height")
    }

    pub fn cap_height(&self) -> Option<f64> {
        self.read_metric("cap height")
    }

    pub fn italic_angle(&self) -> Option<f64> {
        self.read_metric("italic angle")
    }

    /// The master's alignment zones, as (position, size) pairs.
    ///
    /// Mirrors glyphsLib's `GSFontMaster.alignmentZones`: zones the source
    /// stated outright (Glyphs 2) are returned untouched — duplicates,
    /// zero-height zones and all, because blue values are built from exactly
    /// this list. Otherwise (Glyphs 3) they are derived from the metrics: one
    /// zone per metric with a nonzero overshoot, skipping the italic angle.
    ///
    /// Order is not meaningful; callers that care (blue values) sort by
    /// (position, size) as glyphsLib does.
    pub fn alignment_zones(&self) -> &[(OrderedFloat<f64>, OrderedFloat<f64>)] {
        &self.alignment_zones
    }
}

/// Resolves the linked metrics master ID from "Link Metrics..." custom parameters.
///
/// See <https://github.com/googlefonts/glyphsLib/blob/a045b48/Lib/glyphsLib/classes.py#L1641-L1665>
fn resolve_metrics_source_id(
    custom_params: &CustomParameters,
    master_ids_to_names: &IndexMap<String, Option<String>>,
) -> Option<String> {
    // "Link Metrics With First Master" takes precedence over "Link Metrics With Master"
    if custom_params.link_metrics_with_first_master == Some(true) {
        return master_ids_to_names.first().map(|(id, _)| id.clone());
    }

    if let Some(ref source_ref) = custom_params.link_metrics_with_master {
        // Try by master ID first
        if master_ids_to_names.contains_key(source_ref.as_str()) {
            return Some(source_ref.to_string());
        }
        // Try by master name
        if let Some((id, _)) = master_ids_to_names
            .iter()
            .find(|(_, name)| name.as_deref() == Some(source_ref.as_str()))
        {
            return Some(id.clone());
        }
        log::warn!("Source master for metrics not found: '{source_ref}'");
    }

    None
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash, FromPlist)]
struct RawFontMaster {
    id: String,
    name: Option<String>,
    /// v4: inactive masters are not exported
    active: Option<bool>,

    weight: Option<String>,
    width: Option<String>,
    custom: Option<String>,

    weight_value: Option<OrderedFloat<f64>>,
    interpolation_weight: Option<OrderedFloat<f64>>,

    width_value: Option<OrderedFloat<f64>>,
    interpolation_width: Option<OrderedFloat<f64>>,

    custom_value: Option<OrderedFloat<f64>>,

    typo_ascender: Option<i64>,
    typo_descender: Option<OrderedFloat<f64>>,
    typo_line_gap: Option<OrderedFloat<f64>>,
    win_ascender: Option<OrderedFloat<f64>>,
    win_descender: Option<OrderedFloat<f64>>,

    axes_values: Vec<OrderedFloat<f64>>,
    metric_values: Vec<RawMetricValue>, // v3

    ascender: Option<OrderedFloat<f64>>,   // v2
    baseline: Option<OrderedFloat<f64>>,   // v2
    descender: Option<OrderedFloat<f64>>,  // v2
    cap_height: Option<OrderedFloat<f64>>, // v2
    x_height: Option<OrderedFloat<f64>>,   // v2
    #[fromplist(alt_name = "italic angle")]
    italic_angle: Option<OrderedFloat<f64>>, // v2

    alignment_zones: Vec<String>, // v2

    horizontal_stems: Vec<OrderedFloat<f64>>, // v2
    vertical_stems: Vec<OrderedFloat<f64>>,   // v2
    stem_values: Vec<OrderedFloat<f64>>,      // v3, indexed against the font's stems

    custom_parameters: RawCustomParameters,
    number_values: Vec<OrderedFloat<f64>>,
    user_data: BTreeMap<SmolStr, Plist>,

    #[fromplist(ignore)]
    other_stuff: BTreeMap<String, Plist>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash, FromPlist)]
struct RawMetricValue {
    pos: Option<OrderedFloat<f64>>,
    over: Option<OrderedFloat<f64>>,
}

/// A font-level stem definition (Glyphs 3); the values live on each master.
#[derive(Default, Debug, Clone, PartialEq, Eq, Hash, FromPlist)]
struct RawStem {
    name: Option<SmolStr>,
    horizontal: Option<i64>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub struct MetricValue {
    pos: OrderedFloat<f64>,
    over: OrderedFloat<f64>,
}

impl From<RawMetricValue> for MetricValue {
    fn from(src: RawMetricValue) -> MetricValue {
        MetricValue {
            pos: src.pos.unwrap_or_default(),
            over: src.over.unwrap_or_default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Hash)]
pub struct Instance {
    pub name: String,
    pub active: bool,
    /// The "Style Linking" checkboxes of the Instances tab.
    ///
    /// glyphsLib derives `styleMapStyleName` from these two flags and nothing
    /// else — the style *name* is never parsed for "Bold", so an instance
    /// called `Bold` with the box unchecked is style-linked as regular.
    /// <https://github.com/googlefonts/glyphsLib/blob/main/Lib/glyphsLib/builder/names.py#L77-L82>
    pub is_bold: bool,
    pub is_italic: bool,
    pub link_style: Option<String>,
    pub weight_class: Option<u16>,
    pub width_class: Option<u16>,
    // So named to let FromPlist populate it from a field called "type"
    pub type_: InstanceType,
    pub axis_mappings: BTreeMap<String, AxisUserToDesignMap>,
    pub axes_values: Vec<OrderedFloat<f64>>,
    pub custom_parameters: CustomParameters,
    properties: Vec<RawName>, // used for name resolution
}

/// <https://github.com/googlefonts/glyphsLib/blob/6f243c1f732ea1092717918d0328f3b5303ffe56/Lib/glyphsLib/classes.py#L150>
#[derive(Clone, Debug, PartialEq, Hash)]
pub enum InstanceType {
    Single,
    Variable,
}

impl From<&str> for InstanceType {
    fn from(value: &str) -> Self {
        if value.eq_ignore_ascii_case("variable") {
            InstanceType::Variable
        } else {
            InstanceType::Single
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash, FromPlist)]
struct RawInstance {
    name: String,
    exports: Option<i64>,
    active: Option<i64>,
    is_bold: Option<bool>,
    is_italic: Option<bool>,
    link_style: Option<String>,
    type_: Option<String>,
    axes_values: Vec<OrderedFloat<f64>>,

    weight_value: Option<OrderedFloat<f64>>,
    interpolation_weight: Option<OrderedFloat<f64>>,

    width_value: Option<OrderedFloat<f64>>,
    interpolation_width: Option<OrderedFloat<f64>>,

    custom_value: Option<OrderedFloat<f64>>,
    interpolation_custom: Option<OrderedFloat<f64>>,

    weight_class: Option<String>,
    width_class: Option<String>,
    properties: Vec<RawName>,
    custom_parameters: RawCustomParameters,
}

impl RawInstance {
    /// Per glyphsLib both "exports=0" and "active=0" mean inactive
    /// <https://github.com/googlefonts/glyphsLib/blob/6f243c1f732ea1092717918d0328f3b5303ffe56/Lib/glyphsLib/builder/axes.py#L637>
    fn is_active(&self) -> bool {
        self.exports.unwrap_or(1) != 0 && self.active.unwrap_or(1) != 0
    }

    fn is_variable(&self) -> bool {
        self.type_.as_deref().map(InstanceType::from) == Some(InstanceType::Variable)
    }
}

trait GlyphsV2OrderedAxes {
    fn weight_value(&self) -> Option<OrderedFloat<f64>>;
    fn interpolation_weight(&self) -> Option<OrderedFloat<f64>>;
    fn width_value(&self) -> Option<OrderedFloat<f64>>;
    fn interpolation_width(&self) -> Option<OrderedFloat<f64>>;
    fn custom_value(&self) -> Option<OrderedFloat<f64>>;
    fn interpolation_custom(&self) -> Option<OrderedFloat<f64>>;

    fn value_for_nth_axis(&self, nth_axis: usize) -> Result<OrderedFloat<f64>, Error> {
        // Per https://github.com/googlefonts/fontmake-rs/pull/42#pullrequestreview-1211619812
        // the field to use is based on the order in axes NOT the tag.
        // That is, whatever the first axis is, it's value is in the weightValue field. Long sigh.
        // Defaults per https://github.com/googlefonts/fontmake-rs/pull/42#discussion_r1044415236.
        // v2 instances use novel field names so send back several for linear probing.
        Ok(match nth_axis {
            0 => self
                .weight_value()
                .or(self.interpolation_weight())
                .unwrap_or(100.0.into()),
            1 => self
                .width_value()
                .or(self.interpolation_width())
                .unwrap_or(100.0.into()),
            2 => self
                .custom_value()
                .or(self.interpolation_custom())
                .unwrap_or(0.0.into()),
            _ => {
                return Err(Error::StructuralError(format!(
                    "We don't know what field to use for axis {nth_axis}"
                )));
            }
        })
    }

    fn axis_values(&self, axes: &[Axis]) -> Result<Vec<OrderedFloat<f64>>, Error> {
        (0..axes.len())
            .map(|nth_axis| self.value_for_nth_axis(nth_axis))
            .collect::<Result<Vec<OrderedFloat<f64>>, Error>>()
    }
}

impl GlyphsV2OrderedAxes for RawFontMaster {
    fn weight_value(&self) -> Option<OrderedFloat<f64>> {
        self.weight_value
    }

    fn interpolation_weight(&self) -> Option<OrderedFloat<f64>> {
        self.interpolation_weight
    }

    fn width_value(&self) -> Option<OrderedFloat<f64>> {
        self.width_value
    }

    fn interpolation_width(&self) -> Option<OrderedFloat<f64>> {
        self.interpolation_width
    }

    fn custom_value(&self) -> Option<OrderedFloat<f64>> {
        self.custom_value
    }

    fn interpolation_custom(&self) -> Option<OrderedFloat<f64>> {
        // Masters use customValue, not interpolationCustom
        None
    }
}

impl GlyphsV2OrderedAxes for RawInstance {
    fn weight_value(&self) -> Option<OrderedFloat<f64>> {
        self.weight_value
    }

    fn interpolation_weight(&self) -> Option<OrderedFloat<f64>> {
        self.interpolation_weight
    }

    fn width_value(&self) -> Option<OrderedFloat<f64>> {
        self.width_value
    }

    fn interpolation_width(&self) -> Option<OrderedFloat<f64>> {
        self.interpolation_width
    }

    fn custom_value(&self) -> Option<OrderedFloat<f64>> {
        self.custom_value
    }

    fn interpolation_custom(&self) -> Option<OrderedFloat<f64>> {
        self.interpolation_custom
    }
}

fn parse_node_from_string(value: &str) -> Node {
    let mut spl = value.splitn(3, ' ');
    let x = spl.next().unwrap().parse().unwrap();
    let y = spl.next().unwrap().parse().unwrap();
    let pt = Point::new(x, y);
    let mut raw_node_type = spl.next().unwrap();
    // drop the userData dict, we don't use it for compilation
    if raw_node_type.contains('{') {
        raw_node_type = raw_node_type.split('{').next().unwrap().trim_end();
    }
    let node_type = raw_node_type.parse().unwrap();
    Node { pt, node_type }
}

fn parse_node_from_tokenizer(tokenizer: &mut Tokenizer<'_>) -> Result<Node, crate::plist::Error> {
    // (x,y,type)
    let x: f64 = tokenizer.parse()?;
    tokenizer.eat(b',')?;
    let y: f64 = tokenizer.parse()?;
    tokenizer.eat(b',')?;
    let node_type: String = tokenizer.parse()?;
    let node_type = NodeType::from_str(&node_type)
        .map_err(|_| crate::plist::Error::Parse(format!("unknown node type '{node_type}'")))?;

    // Sometimes there is userData; ignore it
    if tokenizer.eat(b',').is_ok() {
        tokenizer.skip_rec()?;
    }

    Ok(Node {
        pt: Point { x, y },
        node_type,
    })
}

impl std::str::FromStr for NodeType {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            // Glyphs 2 style
            "LINE" => Ok(NodeType::Line),
            "LINE SMOOTH" => Ok(NodeType::LineSmooth),
            "OFFCURVE" => Ok(NodeType::OffCurve),
            "CURVE" => Ok(NodeType::Curve),
            "CURVE SMOOTH" => Ok(NodeType::CurveSmooth),
            "QCURVE" => Ok(NodeType::QCurve),
            "QCURVE SMOOTH" => Ok(NodeType::QCurveSmooth),
            // Glyphs 3 style
            "l" => Ok(NodeType::Line),
            "ls" => Ok(NodeType::LineSmooth),
            "o" => Ok(NodeType::OffCurve),
            "c" => Ok(NodeType::Curve),
            "cs" => Ok(NodeType::CurveSmooth),
            "q" => Ok(NodeType::QCurve),
            "qs" => Ok(NodeType::QCurveSmooth),
            _ => Err(format!("unknown node type {s}")),
        }
    }
}

// Hand-parse Node because it doesn't follow the normal structure
impl FromPlist for Node {
    fn parse(tokenizer: &mut Tokenizer<'_>) -> Result<Self, crate::plist::Error> {
        use crate::plist::Error;
        let tok = tokenizer.lex()?;
        let node = match &tok {
            Token::Atom(value) => parse_node_from_string(value),
            Token::String(value) => parse_node_from_string(value),
            Token::OpenParen => {
                let node = parse_node_from_tokenizer(tokenizer)?;
                tokenizer.eat(b')')?;
                node
            }
            _ => return Err(Error::ExpectedString),
        };
        Ok(node)
    }
}

impl Path {
    pub fn new(closed: bool) -> Path {
        Path {
            nodes: Vec::new(),
            closed,
            ..Default::default()
        }
    }

    pub fn add(&mut self, pt: impl Into<Point>, node_type: NodeType) {
        let pt = pt.into();
        self.nodes.push(Node { pt, node_type });
    }

    /// Rotate left by one, placing the first point at the end. This is because
    /// it's what glyphs seems to expect.
    pub fn rotate_left(&mut self, delta: usize) {
        self.nodes.rotate_left(delta);
    }

    pub fn reverse(&mut self) {
        self.nodes.reverse();
    }

    /// get the segment ending at `idx`
    pub(crate) fn get_previous_segment(&self, idx: usize) -> Option<PathSeg> {
        if self.nodes.len() < 2 {
            return None;
        }
        let end = self.nodes.get(idx)?.pt;
        let mut idx = self.prev_idx(idx);
        let prev = self.nodes.get(idx)?;
        if prev.node_type == NodeType::OffCurve {
            idx = self.prev_idx(idx);
            let control1 = self.nodes.get(idx)?;
            if control1.node_type != NodeType::OffCurve {
                // seems extremely unlikely but not exactly impossible, let's at least log?
                log::info!("path for corner component contains unexpected quadratic");
                return Some(QuadBez::new(control1.pt, prev.pt, end).into());
            }
            let start = self.nodes.get(self.prev_idx(idx))?;
            Some(CubicBez::new(start.pt, control1.pt, prev.pt, end).into())
        } else {
            Some(Line::new(prev.pt, end).into())
        }
    }

    /// get the segment beginning at `idx`
    pub(crate) fn get_next_segment(&self, idx: usize) -> Option<PathSeg> {
        if self.nodes.len() < 2 {
            return None;
        }
        let start = self.nodes.get(idx)?.pt;
        let mut idx = self.next_idx(idx);
        let next = self.nodes.get(idx)?;
        if next.node_type == NodeType::OffCurve {
            idx = self.next_idx(idx);
            let control2 = self.nodes.get(idx)?;
            if control2.node_type != NodeType::OffCurve {
                // seems extremely unlikely but not exactly impossible, let's at least log?
                log::info!("path for corner component contains unexpected quadratic");
                return Some(QuadBez::new(start, next.pt, control2.pt).into());
            }
            let end = self.nodes.get(self.next_idx(idx))?;
            Some(CubicBez::new(start, next.pt, control2.pt, end.pt).into())
        } else {
            Some(Line::new(start, next.pt).into())
        }
    }

    pub(crate) fn prev_idx(&self, idx: usize) -> usize {
        if idx == 0 {
            self.nodes.len().saturating_sub(1)
        } else {
            idx - 1
        }
    }

    pub(crate) fn next_idx(&self, idx: usize) -> usize {
        (idx + 1) % self.nodes.len()
    }

    #[cfg(test)]
    pub(crate) fn to_points(&self) -> Vec<Point> {
        self.nodes.iter().map(|n| n.pt).collect()
    }
}

fn v2_to_v3_name(v2_prop: Option<&str>, v3_name: &str) -> Option<RawName> {
    // https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv3.md#properties
    // Keys ending with "s" are localizable that means the second key is values
    v2_prop.map(|value| {
        if v3_name.ends_with('s') {
            RawName {
                key: v3_name.into(),
                value: None,
                values: vec![RawNameValue {
                    language: "dflt".into(),
                    value: value.to_string(),
                }],
            }
        } else {
            RawName {
                key: v3_name.into(),
                value: Some(value.to_string()),
                values: vec![],
            }
        }
    })
}

impl RawFont {
    pub fn load_from_string(raw_content: &str) -> Result<Self, crate::plist::Error> {
        Self::parse_plist(raw_content)
    }

    pub fn load(glyphs_file: &path::Path) -> Result<Self, Error> {
        if glyphs_file.extension() == Some(OsStr::new("glyphspackage")) {
            return Self::load_package(glyphs_file);
        }

        debug!("Read glyphs {glyphs_file:?}");
        let raw_content = fs::read_to_string(glyphs_file).map_err(Error::IoError)?;
        Self::load_from_string(&raw_content)
            .map_err(|e| Error::ParseError(glyphs_file.to_path_buf(), e.to_string()))
    }

    /// load from a .glyphspackage
    fn load_package(glyphs_package: &path::Path) -> Result<RawFont, Error> {
        if !glyphs_package.is_dir() {
            return Err(Error::NotAGlyphsPackage(glyphs_package.to_path_buf()));
        }
        debug!("Read glyphs package {glyphs_package:?}");

        let fontinfo_file = glyphs_package.join("fontinfo.plist");
        let fontinfo_data = fs::read_to_string(&fontinfo_file).map_err(Error::IoError)?;
        let mut raw_font = RawFont::parse_plist(&fontinfo_data)
            .map_err(|e| Error::ParseError(fontinfo_file.to_path_buf(), format!("{e}")))?;

        let mut glyphs: HashMap<SmolStr, RawGlyph> = HashMap::new();
        let glyphs_dir = glyphs_package.join("glyphs");
        if glyphs_dir.is_dir() {
            for entry in fs::read_dir(glyphs_dir).map_err(Error::IoError)? {
                let entry = entry.map_err(Error::IoError)?;
                let path = entry.path();
                if path.extension() == Some(OsStr::new("glyph")) {
                    let glyph_data = fs::read_to_string(&path).map_err(Error::IoError)?;
                    let glyph = RawGlyph::parse_plist(&glyph_data)
                        .map_err(|e| Error::ParseError(path.clone(), e.to_string()))?;
                    if glyph.glyphname.is_empty() {
                        return Err(Error::ParseError(
                            path.clone(),
                            "Glyph dict must have a 'glyphname' key".to_string(),
                        ));
                    }
                    let name = glyph.glyphname.clone();
                    if glyphs.insert(name.clone(), glyph).is_some() {
                        return Err(Error::DuplicateGlyphName(name));
                    }
                }
            }
        }

        // if order.plist file exists, read it and sort glyphs in it accordingly
        let order_file = glyphs_package.join("order.plist");
        let mut ordered_glyphs = Vec::new();
        if order_file.exists() {
            let order_data = fs::read_to_string(&order_file).map_err(Error::IoError)?;
            let order_plist = Plist::parse(&order_data)
                .map_err(|e| Error::ParseError(order_file.to_path_buf(), e.to_string()))?;
            let order = order_plist
                .expect_array()
                .map_err(|e| Error::ParseError(order_file.to_path_buf(), e.to_string()))?;
            for glyph_name in order {
                let glyph_name = glyph_name
                    .expect_string()
                    .map_err(|e| Error::ParseError(order_file.to_path_buf(), e.to_string()))?;
                if let Some(glyph) = glyphs.remove(glyph_name.as_str()) {
                    ordered_glyphs.push(glyph);
                }
            }
        }
        // sort the glyphs not in order.plist by their name
        let mut glyph_names: Vec<_> = glyphs.keys().cloned().collect();
        glyph_names.sort();
        ordered_glyphs.extend(
            glyph_names
                .into_iter()
                .map(|glyph_name| glyphs.remove(&glyph_name).unwrap()),
        );
        assert!(glyphs.is_empty());
        raw_font.glyphs = ordered_glyphs;

        // ignore UIState.plist which stuff like displayStrings that are not used by us

        // v4 moves feature code, kerning and the font note out of fontinfo.plist.
        // We have no use for the note (note.md).
        raw_font.load_package_feature_files(glyphs_package)?;
        let kerning_file = glyphs_package.join("kerning.plist");
        if kerning_file.exists() {
            let kerning_data = fs::read_to_string(&kerning_file).map_err(Error::IoError)?;
            let kerning = RawKerning::parse_plist(&kerning_data)
                .map_err(|e| Error::ParseError(kerning_file.clone(), e.to_string()))?;
            raw_font.kerning_LTR = kerning.kerning_LTR;
            raw_font.kerning_RTL = kerning.kerning_RTL;
            raw_font.kerning_context = kerning.kerning_context;
        }

        Ok(raw_font)
    }

    /// See [`Font::declares_axes`]; must be asked before [`Self::v2_to_v3_axes`] runs.
    ///
    /// <https://github.com/googlefonts/glyphsLib/blob/v6.13.1/Lib/glyphsLib/classes.py#L4890-L4907>
    fn declares_axes(&self) -> bool {
        // glyphsLib's GSFont.axes: a v3 font's own list, a v2 font's "Axes" custom
        // parameter, or - when a v2 font has none - the default (Weight, Width) pair.
        let axes = if self.format_version.is_v2() {
            // GSFont.__init__ seeds a v2 font's axes with the default pair
            self.custom_parameters
                .peek_axes()
                .unwrap_or_else(default_axis_pair)
        } else {
            self.axes.clone()
        };
        // ...which glyphsLib turns back into an "Axes" parameter unless it is just the
        // default pair and nothing else bends the axes. GSAxis equality compares name
        // and tag only, so a *hidden* Width axis still counts as the default one; that
        // is why fontmake loses the hidden flag on such an axis.
        // https://github.com/googlefonts/glyphsLib/blob/v6.13.1/Lib/glyphsLib/classes.py#L1262-L1263
        let is_default_pair = matches!(
            axes.as_slice(),
            [weight, width]
                if weight.name == "Weight" && weight.tag == "wght"
                    && width.name == "Width" && width.tag == "wdth"
        );
        !is_default_pair || self.custom_parameters.contains("Axis Mappings")
    }

    /// Read the code of features, classes and prefixes stored in `features/` (v4)
    fn load_package_feature_files(&mut self, glyphs_package: &path::Path) -> Result<(), Error> {
        let features_dir = glyphs_package.join("features");
        for feature in self
            .classes
            .iter_mut()
            .chain(self.feature_prefixes.iter_mut())
            .chain(self.features.iter_mut())
        {
            let Some(file) = feature.file.take() else {
                continue;
            };
            let path = features_dir.join(&file);
            // the file is named after the feature, never a path elsewhere
            if path::Path::new(&file).file_name() != Some(OsStr::new(&file)) {
                return Err(Error::ParseError(
                    path,
                    "feature file must be a file name in features/".into(),
                ));
            }
            feature.code = fs::read_to_string(&path)
                .map_err(|e| Error::ParseError(path.clone(), e.to_string()))?;
        }
        Ok(())
    }

    fn v2_to_v3_axes(&mut self) -> Result<Vec<String>, Error> {
        let mut tags = Vec::new();
        if let Some(v2_axes) = self.custom_parameters.take_axes() {
            for v2_axis in v2_axes {
                tags.push(v2_axis.tag.clone());
                self.axes.push(v2_axis.clone());
            }
        }

        // Match the defaults from https://github.com/googlefonts/glyphsLib/blob/f6e9c4a29ce764d34c309caef5118c48c156be36/Lib/glyphsLib/builder/axes.py#L526
        // if we have nothing
        if self.axes.is_empty() {
            self.axes = default_axis_definitions();
        }

        if self.axes.len() > 3 {
            return Err(Error::StructuralError(
                "We only understand 0..3 axes for Glyphs v2".into(),
            ));
        }

        // v2 stores values for axes in specific fields, find them and put them into place
        // "Axis position related properties (e.g. weightValue, widthValue, customValue) have been replaced by the axesValues list which is indexed in parallel with the toplevel axes list."
        for master in self.font_master.iter_mut() {
            master.axes_values = master.axis_values(&self.axes)?;
        }
        for instance in self.instances.iter_mut() {
            instance.axes_values = instance.axis_values(&self.axes)?;
        }

        Ok(tags)
    }

    fn v2_to_v3_metrics(&mut self) -> Result<(), Error> {
        // setup storage for the basic metrics
        self.metrics = V3_METRIC_NAMES
            .iter()
            .map(|n| RawMetric {
                type_: n.to_string(),
                ..Default::default()
            })
            .collect();

        let mut used_metrics = [false; 6];
        // first which metric occurs in any master:
        for m in &self.font_master {
            for (i, val) in [
                m.ascender,
                m.baseline,
                m.descender,
                m.cap_height,
                m.x_height,
                m.italic_angle,
            ]
            .iter()
            .enumerate()
            {
                used_metrics[i] |= val.is_some();
            }
        }

        // add only used metrics to the metric list
        self.metrics = V3_METRIC_NAMES
            .into_iter()
            .zip(used_metrics)
            .filter(|(_, used)| *used)
            .map(|(name, _)| RawMetric {
                type_: name.to_string(),
                ..Default::default()
            })
            .collect();

        let mut non_metric_alignment_zones = vec![vec![]; self.font_master.len()];

        // in each font master setup the parallel array
        for (i, master) in self.font_master.iter_mut().enumerate() {
            // each master has to have an entry for each defined metric,
            // even if it is 'None', and they need to be in the same order
            // as in the self.metrics list.
            let mut metric_values = vec![RawMetricValue::default(); self.metrics.len()];
            for (metric_idx, name) in self.metrics.iter().enumerate() {
                let value = match name.type_.as_ref() {
                    "ascender" => master.ascender,
                    "baseline" => master.baseline,
                    "descender" => master.descender,
                    "cap height" => master.cap_height,
                    "x-height" => master.x_height,
                    "italic angle" => master.italic_angle,
                    _ => unreachable!("only these values exist in V3_METRIC_NAMES"),
                };
                metric_values[metric_idx].pos = value;
            }

            // "alignmentZones is now a set of over (overshoot) properties attached to metrics"
            for alignment_zone in &master.alignment_zones {
                let Some((pos, over)) = parse_alignment_zone(alignment_zone) else {
                    warn!("Confusing alignment zone '{alignment_zone}', skipping");
                    continue;
                };

                // skip zero-height zones
                if over == 0. {
                    continue;
                }

                // special handling for this; we assume it's the baseline, and
                // we know where that is in our vec (and it has pos: None, set
                // above)
                if pos == 0. {
                    if let Some((idx, _)) = self
                        .metrics
                        .iter()
                        .enumerate()
                        .find(|(_, name)| name.type_ == "baseline")
                    {
                        metric_values[idx].over = Some(over);
                    }
                    // A master that never states a baseline has no metric to
                    // hang this on, and the zone is lost here — but only from
                    // the metrics. The blue values read
                    // `explicit_alignment_zones`, which keeps every zone.
                    continue;
                }

                // now look for a metric that has the same position as this zone
                // this is quadratic but N is small
                if let Some(metric) = metric_values.iter_mut().find(|x| x.pos == Some(pos)) {
                    metric.over = Some(over);
                } else {
                    non_metric_alignment_zones[i].push((pos, over))
                }
            }
            master.metric_values = metric_values;
        }

        // now handle any non-metric alignment zones, converting them to metrics.
        // first we assign a name to each unique position:
        let mut new_metrics = HashMap::new();
        for pos in non_metric_alignment_zones
            .iter()
            .flat_map(|master| master.iter().map(|(pos, _)| *pos))
        {
            if !new_metrics.contains_key(&pos) {
                let next_zone = new_metrics.len() + 1;
                let idx = self.metrics.len();
                self.metrics.push(RawMetric {
                    type_: format!("zone {next_zone}"),
                    ..Default::default()
                });
                new_metrics.insert(pos, idx);
            }
        }

        // flip our map, so it's ordered on index:
        let new_metrics: BTreeMap<_, _> = new_metrics.into_iter().map(|(k, v)| (v, k)).collect();

        // then for each master, add a metric value for each newly named metric
        for (idx, metrics) in non_metric_alignment_zones.into_iter().enumerate() {
            for pos_to_add in new_metrics.values().copied() {
                let to_add = metrics.iter().copied().find_map(|(pos, over)| {
                    (pos == pos_to_add).then_some(RawMetricValue {
                        pos: Some(pos),
                        over: Some(over),
                    })
                });

                self.font_master[idx]
                    .metric_values
                    .push(to_add.unwrap_or_default());
            }
        }
        Ok(())
    }

    /// Name masters that have no name, matching glyphsLib's `GSFontMaster.name`.
    fn default_master_names(&mut self) {
        // in Glyphs 2, masters don't have a single 'name' attribute, but rather
        // a concatenation of three other optional attributes weirdly called
        // 'width', 'weight' and 'custom' (in exactly this order).
        // The first two can only contain few predefined values, the last one is
        // residual and free-form. 'width' and 'weight' default to 'Regular'
        // when omitted in the source, 'custom' to the empty string; a Glyphs 3
        // master with no 'name' attribute is 'Regular' too. See:
        // https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv2.md
        // https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv3.md
        // https://github.com/googlefonts/glyphsLib/blob/6.13.1/Lib/glyphsLib/classes.py#L1605-L1610
        //
        // Each is one whole component of the name, never a bag of words:
        // 'custom = "Regular Italic"' names a master "Regular Italic", not
        // "Italic". Only a component that is *exactly* "Regular" is redundant,
        // and even then only while another component is left to name the
        // master. glyphsLib's GSFontMaster._joinName:
        // https://github.com/googlefonts/glyphsLib/blob/6.13.1/Lib/glyphsLib/classes.py#L1714-L1725
        //
        // This runs after v2_to_v3, so the italic angle is read from the
        // metrics, where both versions keep it by then.
        let italic_angle_idx = self.metrics.iter().position(|m| m.type_ == "italic angle");
        for master in self.font_master.iter_mut() {
            if master.name.is_some() {
                continue;
            }

            let custom = master.custom.as_deref().unwrap_or_default();
            let mut names = [
                master.width.as_deref().unwrap_or("Regular"),
                master.weight.as_deref().unwrap_or("Regular"),
                custom,
            ]
            .into_iter()
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>();

            // Drop the redundant "Regular"s, but never the last name standing
            while names.len() > 1
                && let Some(idx) = names.iter().position(|name| *name == "Regular")
            {
                names.remove(idx);
            }

            let is_italic = italic_angle_idx
                .and_then(|idx| master.metric_values.get(idx))
                .and_then(|value| value.pos)
                .is_some_and(|angle| angle != 0.0);
            let name = if is_italic && names == ["Regular"] {
                // A master with nothing but an italic angle is the Italic
                "Italic".to_string()
            } else {
                // glyphsLib asks only whether *custom* already says Italic or
                // Oblique; we ask it of every component, so that a weight or
                // width saying so doesn't earn a second "Italic" either.
                // https://github.com/googlefonts/fontc/issues/1175
                if is_italic
                    && !names
                        .iter()
                        .any(|name| name.contains("Italic") || name.contains("Oblique"))
                {
                    names.push("Italic");
                }
                names.join(" ")
            };
            master.name = Some(name);
        }
    }

    fn v2_to_v3_names(&mut self) -> Result<(), Error> {
        // The copyright, designer, designerURL, manufacturer, manufacturerURL top-level entries
        // have been moved into new top-level properties dictionary and made localizable.
        // Take properties to avoid incompatible borrowing against self
        let mut properties = std::mem::take(&mut self.properties);

        properties.extend(v2_to_v3_name(self.copyright.as_deref(), "copyrights"));
        properties.extend(v2_to_v3_name(self.designer.as_deref(), "designers"));
        properties.extend(v2_to_v3_name(self.designerURL.as_deref(), "designerURL"));
        properties.extend(v2_to_v3_name(self.manufacturer.as_deref(), "manufacturers"));
        properties.extend(v2_to_v3_name(
            self.manufacturerURL.as_deref(),
            "manufacturerURL",
        ));

        // glyphsLib tries both long and short names, with short names taking precedence
        //https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577f456d64ebe9993818770e170454/Lib/glyphsLib/builder/custom_params.py#L258
        let mut v2_to_v3_param = |v2_names: &[&str], v3_name: &str| {
            if properties.iter().any(|n| n.key == v3_name && !n.is_empty()) {
                return;
            }
            for v2_name in v2_names {
                if let Some(value) = v2_to_v3_name(
                    self.custom_parameters.take_string(v2_name).as_deref(),
                    v3_name,
                ) {
                    properties.push(value);
                    return;
                }
            }
        };

        v2_to_v3_param(&["description", "openTypeNameDescription"], "descriptions");
        v2_to_v3_param(&["licenseURL", "openTypeNameLicenseURL"], "licenseURL");
        v2_to_v3_param(&["versionString", "openTypeNameVersion"], "versionString");
        v2_to_v3_param(&["compatibleFullName"], "compatibleFullNames");
        v2_to_v3_param(&["license", "openTypeNameLicense"], "licenses");
        v2_to_v3_param(&["uniqueID", "openTypeNameUniqueID"], "uniqueID");
        v2_to_v3_param(&["trademark"], "trademarks");
        v2_to_v3_param(&["sampleText", "openTypeNameSampleText"], "sampleTexts");
        v2_to_v3_param(&["postscriptFullName"], "postscriptFullName");
        v2_to_v3_param(&["postscriptFontName"], "postscriptFontName");
        v2_to_v3_param(
            &["WWSFamilyName", "openTypeNameWWSFamilyName"],
            "WWSFamilyName",
        );
        v2_to_v3_param(&["vendorID", "openTypeOS2VendorID"], "vendorID");

        self.properties = properties;

        Ok(())
    }

    fn v2_to_v3_instances(&mut self) -> Result<(), Error> {
        for instance in self.instances.iter_mut() {
            if let Some(custom_weight_class) = instance.custom_parameters.take("weightClass") {
                instance.weight_class = custom_weight_class.to_string().into();
            }
            if let Some(custom_width_class) = instance.custom_parameters.take("widthClass") {
                instance.width_class = custom_width_class.to_string().into();
            }

            // Glyphs 2 instances keep their names in custom parameters, which
            // Glyphs 3 turns into properties when it opens the file; it ignores
            // these parameters in a Glyphs 3 file. The vendor and version
            // parameters stay live in both, so they stay custom parameters.
            for (keys, property) in [
                (&["familyName"][..], "familyNames"),
                (&["postscriptFontName"][..], "postscriptFontName"),
                (
                    &["preferredFamilyName", "openTypeNamePreferredFamilyName"][..],
                    "preferredFamilyNames",
                ),
                (
                    &[
                        "preferredSubfamilyName",
                        "openTypeNamePreferredSubfamilyName",
                    ][..],
                    "preferredSubfamilyNames",
                ),
                (
                    &["WWSFamilyName", "openTypeNameWWSFamilyName"][..],
                    "WWSFamilyName",
                ),
                (
                    &["WWSSubfamilyName", "openTypeNameWWSSubfamilyName"][..],
                    "WWSSubfamilyName",
                ),
                (&["styleMapFamilyName"][..], "styleMapFamilyNames"),
                (&["styleMapStyleName"][..], "styleMapStyleNames"),
                (&["postscriptFullName"][..], "postscriptFullName"),
                (&["license", "openTypeNameLicense"][..], "licenses"),
                (&["licenseURL", "openTypeNameLicenseURL"][..], "licenseURL"),
                (&["trademark"][..], "trademarks"),
                (
                    &["description", "openTypeNameDescription"][..],
                    "descriptions",
                ),
                (&["sampleText", "openTypeNameSampleText"][..], "sampleTexts"),
                (&["uniqueID", "openTypeNameUniqueID"][..], "uniqueID"),
            ] {
                if let Some(name) = keys
                    .iter()
                    .find_map(|key| instance.custom_parameters.take_string(key))
                {
                    instance
                        .properties
                        .extend(v2_to_v3_name(Some(&name), property));
                }
            }
        }

        Ok(())
    }

    fn v2_to_v3_layer_attributes(&mut self) {
        for raw_glyph in self.glyphs.iter_mut() {
            for layer in raw_glyph.layers.iter_mut() {
                layer.v2_to_v3_attributes();
            }
        }
    }

    /// Replace named instance weight and width classes with their numbers.
    ///
    /// Names are the Glyphs 2 spelling and the Glyphs 3 format defines both
    /// fields as integers, but glyphsLib writes the names in v3 files too and
    /// Glyphs.app reads either, so do the same for both versions.
    fn normalize_instance_classes(&mut self) -> Result<(), Error> {
        for instance in self.instances.iter_mut() {
            for (tag, opt) in [
                ("wght", &mut instance.weight_class),
                ("wdth", &mut instance.width_class),
            ] {
                let Some(value) = opt.as_ref() else {
                    continue;
                };
                if f64::from_str(value).is_ok() {
                    continue;
                };
                let Some(value) = lookup_class_value(tag, value) else {
                    return Err(Error::UnknownValueName(value.clone()));
                };
                let _ = opt.insert(value.to_string());
            }
        }
        Ok(())
    }

    /// Move v4 data to where v3 keeps it.
    ///
    /// Returns the ids of inactive masters, which have been removed.
    ///
    /// <https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs4/GlyphsFileFormat/GlyphsFileFormatv4.md>
    fn v4_to_v3(&mut self) -> Result<HashSet<String>, Error> {
        // v4 drops the top-level familyName in favor of the familyNames property
        if self.family_name.is_empty()
            && let Some(name) = self
                .properties
                .iter()
                .find(|p| p.key == "familyNames")
                .and_then(RawName::get_value)
        {
            self.family_name = name.to_string();
        }

        // axes can have localized names instead of a name
        for axis in self.axes.iter_mut() {
            let names = std::mem::take(&mut axis.names);
            if axis.name.is_empty() {
                let localized = RawName {
                    values: names,
                    ..Default::default()
                };
                axis.name = localized.get_value().unwrap_or_default().to_string();
            }
        }

        // instances name themselves with a localized styleNames property
        for instance in self.instances.iter_mut() {
            if !instance.name.is_empty() {
                continue;
            }
            if let Some(idx) = instance
                .properties
                .iter()
                .position(|p| p.key == "styleNames")
            {
                let style_names = instance.properties.remove(idx);
                instance.name = style_names.get_value().unwrap_or_default().to_string();
            }
        }

        if !self.kerning_context.is_empty() {
            warn!(
                "contextual kerning (kerningContext) is not supported; ignoring {} contexts",
                self.kerning_context.len()
            );
        }

        // Inactive masters are not exported; drop them before anything
        // (default master, axis mappings, instances) looks at the masters.
        let inactive: HashSet<String> = self
            .font_master
            .iter()
            .filter(|m| m.active == Some(false))
            .map(|m| m.id.clone())
            .collect();
        if !inactive.is_empty() {
            self.font_master.retain(|m| m.active != Some(false));
            if self.font_master.is_empty() {
                return Err(Error::StructuralError("all masters are inactive".into()));
            }
            warn!("ignoring inactive masters {inactive:?}");
        }
        Ok(inactive)
    }

    /// `<See https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv3.md#differences-between-version-2>`
    fn v2_to_v3(&mut self) -> Result<(), Error> {
        self.v2_to_v3_axes()?;
        self.v2_to_v3_metrics()?;
        self.v2_to_v3_instances()?;
        self.v2_to_v3_names()?; // uses instances
        self.v2_to_v3_layer_attributes();
        Ok(())
    }
}

// in the form '{INT, INT}'
fn parse_alignment_zone(zone: &str) -> Option<(OrderedFloat<f64>, OrderedFloat<f64>)> {
    let (one, two) = zone.split_once(',')?;
    let one = one.trim_start_matches(['{', ' ']).parse::<i32>().ok()?;
    let two = two.trim_start().trim_end_matches('}').parse::<i32>().ok()?;
    Some((OrderedFloat(one as f64), OrderedFloat(two as f64)))
}

fn make_glyph_order(
    glyphs: &[RawGlyph],
    custom_order: Option<Vec<SmolStr>>,
) -> Result<Vec<SmolStr>, Error> {
    let mut valid_names = HashSet::new();
    for glyph in glyphs {
        if !valid_names.insert(&glyph.glyphname) {
            return Err(Error::DuplicateGlyphName(glyph.glyphname.clone()));
        }
    }
    let mut glyph_order = Vec::new();

    // Add all valid glyphOrder entries in order
    // See https://github.com/googlefonts/fontmake-rs/pull/43/files#r1044627972
    for name in custom_order.into_iter().flatten() {
        if valid_names.remove(&name) {
            glyph_order.push(name.clone());
        }
    }

    // Add anything left over in file order
    glyph_order.extend(
        glyphs
            .iter()
            .filter(|g| valid_names.contains(&g.glyphname))
            .map(|g| g.glyphname.clone()),
    );

    Ok(glyph_order)
}

// glyphs2 uses hex, glyphs3 uses base10
fn parse_codepoint_str(s: &str, radix: u32) -> Vec<u32> {
    s.split(',')
        .map(|cp| u32::from_str_radix(cp, radix).unwrap())
        .collect()
}

/// <https://github.com/googlefonts/glyphsLib/blob/6f243c1f732ea1092717918d0328f3b5303ffe56/Lib/glyphsLib/builder/axes.py#L578>
fn default_master_idx(raw_font: &mut RawFont) -> usize {
    // Prefer an explicit origin
    // https://github.com/googlefonts/fontmake-rs/issues/44
    let font_origin = raw_font
        .custom_parameters
        .take_string("Variable Font Origin");
    // Glyphs 3 saves the origin on the variable font instance, where it overrides
    // the font-level one. Glyphs exports one font per variable instance; we build
    // a single one, so the first active variable instance decides.
    let mut instance_origin = None;
    for instance in raw_font.instances.iter_mut().filter(|i| i.is_variable()) {
        let origin = instance
            .custom_parameters
            .take_string("Variable Font Origin");
        if instance.is_active() && instance_origin.is_none() {
            instance_origin = Some(origin);
        }
    }
    // Glyphs accepts a master id or, failing that, a master name
    if let Some(master_idx) = instance_origin
        .flatten()
        .or(font_origin)
        .and_then(|origin| {
            let masters = &raw_font.font_master;
            masters
                .iter()
                .position(|master| master.id == origin)
                .or_else(|| {
                    masters
                        .iter()
                        .position(|master| master.name.as_deref() == Some(origin.as_str()))
                })
        })
    {
        return master_idx;
    }

    // No explicit origin, try to pick a winner

    // Contenders: (ordinal, words in name) for all masters that have names
    let contenders = raw_font
        .font_master
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            m.name
                .as_deref()
                .map(|name| (i, whitespace_separated_tokens(name)))
        })
        .collect::<Vec<_>>();

    // EARLY EXIT: no contenders, just pick 0
    if contenders.is_empty() {
        return 0;
    }

    // In Python find_base_style <https://github.com/googlefonts/glyphsLib/blob/9d5828d874110c42dfc5f542db8eb84f88641eb5/Lib/glyphsLib/builder/axes.py#L652-L663>
    let mut common_words = contenders[0].1.clone();
    for (_, words) in contenders.iter().skip(1) {
        common_words.retain(|w| words.contains(w));
    }

    // Find the best match:
    //   Find the common words in the master names
    //   If any master is named exactly that, it wins
    //      "Foo Bar" is the best match for {Foo Bar Donkey, Foo Bar Cat, Foo Bar}
    //   Otherwise, a master whose name matches the common words if we delete "Regular" wins
    //      "Foo Bar Regular" is the best match for {Foo Bar Italic, Foo Bar Majestic, Foo Bar Regular}
    let mut best_idx = 0;
    for (idx, mut words) in contenders {
        // if name exactly matches common words you just win
        if *common_words == words {
            best_idx = idx;
            break;
        }

        // if our words excluding "Regular" match we're the best
        // a subsequent contender could match exactly so we don't win yet
        words.retain(|w| *w != "Regular");
        if *common_words == words {
            best_idx = idx;
        }
    }
    best_idx
}

fn whitespace_separated_tokens(s: &str) -> Vec<&str> {
    s.split_whitespace().collect()
}

fn axis_index(axes: &[Axis], pred: impl Fn(&Axis) -> bool) -> Option<usize> {
    axes.iter()
        .enumerate()
        .find_map(|(i, a)| if pred(a) { Some(i) } else { None })
}

fn user_to_design_from_axis_mapping(
    from: &mut RawFont,
) -> Option<BTreeMap<String, AxisUserToDesignMap>> {
    let mappings = from.custom_parameters.take_axis_mappings()?;
    let mut axis_mappings: BTreeMap<String, AxisUserToDesignMap> = BTreeMap::new();
    for mapping in mappings {
        let Some(axis_index) = axis_index(&from.axes, |a| a.tag == mapping.tag) else {
            log::warn!(
                "axis mapping includes tag {:?} not included in font",
                mapping.tag
            );
            continue;
        };
        let axis_name = &from.axes.get(axis_index).unwrap().name;
        for (user, design) in mapping.user_to_design.iter() {
            axis_mappings
                .entry(axis_name.clone())
                .or_default()
                .add_if_new(*user, *design);
        }
    }
    if axis_mappings.is_empty() {
        return None;
    }
    Some(axis_mappings)
}

fn user_to_design_from_axis_location(
    from: &mut RawFont,
) -> Option<BTreeMap<String, AxisUserToDesignMap>> {
    // glyphsLib only trusts Axis Location when all masters have it, match that
    // https://github.com/googlefonts/fontmake-rs/pull/83#discussion_r1065814670
    let master_locations: Vec<_> = from
        .font_master
        .iter_mut()
        .filter_map(|m| m.custom_parameters.take_axis_locations())
        .collect();
    if master_locations.len() != from.font_master.len() {
        if !master_locations.is_empty() {
            warn!(
                "{}/{} masters have Axis Location; ignoring",
                master_locations.len(),
                from.font_master.len()
            );
        }
        return None;
    }

    let mut axis_mappings: BTreeMap<String, AxisUserToDesignMap> = BTreeMap::new();
    for (master, axis_locations) in from.font_master.iter().zip(master_locations) {
        // masters' Axis Locations custom parameters can reference axes that aren't defined in the font,
        // so take font axes as the source of truth.
        for (idx, axis) in from.axes.iter().enumerate() {
            let Some(axis_location) = axis_locations.iter().find(|loc| loc.axis_name == axis.name)
            else {
                continue;
            };
            let user = axis_location.location;
            let design = master.axes_values[idx];
            // Last master wins, matching glyphsLib overwrite semantics:
            // https://github.com/googlefonts/glyphsLib/blob/71f487f9d24e/Lib/glyphsLib/builder/axes.py#L221
            let old = axis_mappings
                .entry(axis_location.axis_name.clone())
                .or_default()
                .add_or_replace(user, design);
            if let Some(old) = old {
                let name = master.name.as_deref().unwrap_or(&master.id);
                warn!(
                    "Axis {}: master '{}' redefines mapping for user \
                     location {user} from {old} to {design}",
                    axis.name, name
                );
            }
        }
    }
    Some(axis_mappings)
}

impl AxisUserToDesignMap {
    fn add_if_new(&mut self, user: OrderedFloat<f64>, design: OrderedFloat<f64>) {
        // only keys (input/user-space) should be unique, values (output/design-space) can be duplicated
        if self.0.iter().any(|(u, _)| *u == user) {
            return;
        }
        self.0.push((user, design));
    }

    /// Insert or overwrite mapping for `user`.
    /// Returns the previous design value if an existing entry was overwritten.
    fn add_or_replace(
        &mut self,
        user: OrderedFloat<f64>,
        design: OrderedFloat<f64>,
    ) -> Option<OrderedFloat<f64>> {
        if let Some(entry) = self.0.iter_mut().find(|(u, _)| *u == user) {
            if entry.1 != design {
                let old = entry.1;
                entry.1 = design;
                return Some(old);
            }
        } else {
            self.0.push((user, design));
        }
        None
    }

    fn add_identity_map(&mut self, value: OrderedFloat<f64>) {
        // no duplicate keys nor values allowed
        if self.0.iter().any(|(u, d)| *u == value || *d == value) {
            return;
        }
        self.0.push((value, value));
    }

    pub fn iter(&self) -> impl Iterator<Item = &(OrderedFloat<f64>, OrderedFloat<f64>)> {
        self.0.iter()
    }

    pub fn is_identity(&self) -> bool {
        self.0.iter().all(|(u, d)| u == d)
    }

    /// The user location that `design` interpolates to, rounded to 16.16
    /// like in fvar, if it's within the mapping
    fn user_at(&self, design: OrderedFloat<f64>) -> Option<OrderedFloat<f64>> {
        let mut points: Vec<_> = self.0.iter().map(|(u, d)| (*d, *u)).collect();
        points.sort();
        let w = points
            .windows(2)
            .find(|w| w[0].0 <= design && design <= w[1].0)?;
        let ((d0, u0), (d1, u1)) = (w[0], w[1]);
        let user = if d0 == d1 {
            u0.0
        } else {
            u0.0 + (u1.0 - u0.0) * (design.0 - d0.0) / (d1.0 - d0.0)
        };
        Some(OrderedFloat(
            write_fonts::types::Fixed::from_f64(user).to_f64(),
        ))
    }

    /// The mapping with its end segments extended out to the min and max
    /// masters beyond them, whether it increases or decreases.
    ///
    /// The masters get the user location the segment on their side
    /// extrapolates to, rounded to 16.16 like in fvar. None if the mapping has
    /// a single point, if none of its points is within the masters (the
    /// extended mapping would then keep none of the instances' user locations),
    /// if that segment is flat, or if the user location isn't valid for the
    /// axis.
    fn extended_to_masters(
        &self,
        tag: &str,
        min: OrderedFloat<f64>,
        max: OrderedFloat<f64>,
    ) -> Option<Self> {
        let mut points: Vec<_> = self.0.iter().map(|(u, d)| (*d, *u)).collect();
        points.sort();
        if points.len() < 2 || !points.iter().any(|(d, _)| min <= *d && *d <= max) {
            return None;
        }
        let (first, last) = (points[0].0, points[points.len() - 1].0);
        let mut extended = self.clone();
        for design in [min, max] {
            let ((d0, u0), (d1, u1)) = if design < first {
                (points[0], points[1])
            } else if design > last {
                (points[points.len() - 2], points[points.len() - 1])
            } else {
                continue;
            };
            if d0 == d1 || u0 == u1 {
                return None;
            }
            let user = u0.0 + (design.0 - d0.0) * (u1.0 - u0.0) / (d1.0 - d0.0);
            let user = write_fonts::types::Fixed::from_f64(user).to_f64();
            // the valid fvar ranges of the registered axes; beyond them,
            // extending the instances' mapping isn't a sensible guess
            let valid = match tag {
                "wght" => (1.0..=1000.0).contains(&user),
                "wdth" => user > 0.0,
                _ => true,
            };
            if !valid {
                return None;
            }
            extended.add_if_new(OrderedFloat(user), design);
        }
        Some(extended)
    }
}

impl UserToDesignMapping {
    /// From most to least preferred: Axis Mappings, Axis Location, mappings from instances, assume user == design
    ///
    /// <https://github.com/googlefonts/glyphsLib/blob/6f243c1f732ea1092717918d0328f3b5303ffe56/Lib/glyphsLib/builder/axes.py#L155>
    fn new(from: &mut RawFont, instances: &[Instance], default_master_idx: usize) -> Self {
        let from_axis_mapping = user_to_design_from_axis_mapping(from);
        let from_axis_location = user_to_design_from_axis_location(from);
        let from_instances_only = from_axis_mapping.is_none() && from_axis_location.is_none();
        let (result, incomplete_mapping) = match (from_axis_mapping, from_axis_location) {
            (Some(from_mapping), Some(..)) => {
                warn!("Axis Mapping *and* Axis Location are defined; using Axis Mapping");
                (from_mapping, false)
            }
            (Some(from_mapping), None) => (from_mapping, false),
            (None, Some(from_location)) => (from_location, true),
            (None, None) => (BTreeMap::new(), true),
        };
        let mut result = Self(result);
        if incomplete_mapping {
            //https://github.com/googlefonts/glyphsLib/blob/682ff4b17/Lib/glyphsLib/builder/axes.py#L251
            result.add_instance_mappings(instances);
            if from_instances_only {
                result.check_instance_mappings_against_masters(from, default_master_idx);
            }
            result.trim_to_masters(from);
            if result.0.is_empty() || result.0.values().all(|v| v.is_identity()) {
                result.add_master_mappings_if_new(from);
            }
        }
        result
    }

    pub fn contains(&self, axis_name: &str) -> bool {
        self.0.contains_key(axis_name)
    }

    pub fn get(&self, axis_name: &str) -> Option<&AxisUserToDesignMap> {
        self.0.get(axis_name)
    }

    /// Last instance wins, matching glyphsLib overwrite semantics:
    /// * <https://github.com/googlefonts/glyphsLib/blob/71f487f9d24e/Lib/glyphsLib/builder/axes.py#L153>
    fn add_instance_mappings(&mut self, instances: &[Instance]) {
        for instance in instances
            .iter()
            .filter(|i| i.active && i.type_ == InstanceType::Single)
        {
            for (axis_name, inst_mapping) in instance.axis_mappings.iter() {
                let entry = self.0.entry(axis_name.clone()).or_default();
                for (user, design) in inst_mapping.iter() {
                    if let Some(old) = entry.add_or_replace(*user, *design) {
                        warn!(
                            "Axis {axis_name}: instance '{}' redefines mapping for user \
                             location {user} from {old} to {design}",
                            instance.name
                        );
                    }
                }
            }
        }
    }

    /// Check the mappings from instances against the masters, like glyphsLib
    /// (<https://github.com/googlefonts/glyphsLib/pull/1197>).
    ///
    /// A mapping that doesn't span all the masters would leave some out, or not
    /// even reach the default one, so we extend its end segments out to them
    /// (see `AxisUserToDesignMap::extended_to_masters`). When that isn't
    /// possible (e.g. the single instance of a single-master font, left at the
    /// default weight value), we remove it: without a mapping, user and design
    /// locations are the same, like in Glyphs.app.
    ///
    /// The default, min and max masters, when between two instances, get the
    /// user location they interpolate to, rounded to 16.16, as a mapping point
    /// (see also `trim_to_masters`).
    fn check_instance_mappings_against_masters(
        &mut self,
        from: &RawFont,
        default_master_idx: usize,
    ) {
        for (idx, axis) in from.axes.iter().enumerate() {
            let Some(mapping) = self.0.get_mut(&axis.name) else {
                continue;
            };
            if mapping.is_identity() {
                continue;
            }
            let masters: Vec<_> = from
                .font_master
                .iter()
                .filter_map(|m| m.axes_values.get(idx).copied())
                .collect();
            let covers = |design: &OrderedFloat<f64>| {
                mapping.iter().any(|(_, d)| d <= design) && mapping.iter().any(|(_, d)| d >= design)
            };
            // to_ir_axis needs mapping points at the default, min and max masters
            let (Some(min), Some(max)) =
                (masters.iter().min().copied(), masters.iter().max().copied())
            else {
                continue;
            };
            if !masters.iter().all(covers) {
                let Some(extended) = mapping.extended_to_masters(&axis.tag, min, max) else {
                    warn!(
                        "Axis {}: not using the mapping from the instances, as they don't \
                         span all the masters; add Axis Location parameters to the masters \
                         to map the axis",
                        axis.name
                    );
                    self.0.remove(&axis.name);
                    continue;
                };
                warn!(
                    "Axis {}: the instances don't span all the masters, extending their \
                     mapping out to the masters; add Axis Location parameters to the \
                     masters to map the axis explicitly",
                    axis.name
                );
                *mapping = extended;
            }
            let default = from
                .font_master
                .get(default_master_idx)
                .and_then(|m| m.axes_values.get(idx).copied());
            for design in [default, Some(min), Some(max)].into_iter().flatten() {
                if mapping.iter().any(|(_, d)| *d == design) {
                    continue;
                }
                let Some(user) = mapping.user_at(design) else {
                    continue;
                };
                if Some(design) == default {
                    warn!(
                        "Axis {}: no instance is at the default master, mapping it to the \
                         interpolated user location {user}; add an instance or Axis Location \
                         parameters to map it explicitly",
                        axis.name
                    );
                }
                mapping.add_or_replace(user, design);
            }
        }
    }

    /// Remove the mapping points beyond the min and max masters, so the axis
    /// only spans them: instances beyond them would need extrapolating. The
    /// min and max masters, if between two points, get the user location they
    /// interpolate to.
    fn trim_to_masters(&mut self, from: &RawFont) {
        for (idx, axis) in from.axes.iter().enumerate() {
            let Some(mapping) = self.0.get_mut(&axis.name) else {
                continue;
            };
            let masters = from
                .font_master
                .iter()
                .filter_map(|m| m.axes_values.get(idx).copied());
            let (Some(min), Some(max)) = (masters.clone().min(), masters.max()) else {
                continue;
            };
            let untrimmed = mapping.clone();
            mapping.0.retain(|(_, d)| min <= *d && *d <= max);
            if mapping.0.len() == untrimmed.0.len() {
                continue;
            }
            for design in [min, max] {
                if mapping.iter().any(|(_, d)| *d == design) {
                    continue;
                }
                if let Some(user) = untrimmed.user_at(design) {
                    mapping.add_if_new(user, design);
                }
            }
        }
    }

    fn add_master_mappings_if_new(&mut self, from: &RawFont) {
        for master in from.font_master.iter() {
            for (axis, value) in from.axes.iter().zip(&master.axes_values) {
                self.0
                    .entry(axis.name.clone())
                    .or_default()
                    .add_identity_map(*value);
            }
        }
    }
}

impl RawShape {
    /// Build the shape, or `None` for shapes that draw no outline.
    ///
    /// `context` names the glyph and layer, for warnings. An `Err` is a
    /// description of what is wrong with the shape.
    fn build(self, format_version: FormatVersion, context: &str) -> Result<Option<Shape>, String> {
        let from = self;
        // TODO: handle numerous unsupported attributes
        // See <https://github.com/schriftgestalt/GlyphsSDK/blob/Glyphs3/GlyphsFileFormat/GlyphsFileFormatv3.md#differences-between-version-2>

        // Glyphs 4 can put images and shape groups among the shapes. Neither
        // draws an outline: images are bitmaps, which we don't compile, and a
        // group entry only carries attributes for its member shapes, which
        // are listed alongside it.
        if from.group_id.is_some() {
            if from.attributes != RawShapeAttributes::default() {
                log_once_warn!("{context}: shape group attributes are not supported");
            }
            return Ok(None);
        }
        if from.image_path.is_some() || from.image_url.is_some() {
            log_once_warn!("{context}: image shapes are not supported and were ignored");
            return Ok(None);
        }
        if from.attributes.hidden == Some(true) {
            return Err("hidden shapes are not supported".into());
        }
        match from.attributes.mask.unwrap_or_default() {
            0 => (),
            1 => return Err("subtracting mask shapes are not supported".into()),
            _ => return Err("intersecting mask shapes are not supported".into()),
        }
        if from.attributes.opacity.is_some_and(|o| o != 1.0)
            || from.attributes.compositing.is_some()
        {
            log_once_warn!("{context}: shape opacity and compositing are not supported");
        }
        let attributes = from.attributes.cook(format_version)?;

        let shape = if let Some(glyph_name) = from.glyph_name {
            assert!(!glyph_name.is_empty(), "A pointless component");

            // V3 vs v2: The transform entry has been replaced by angle, pos, scale and slant.
            let mut transform = if let Some(transform) = from.transform {
                Affine::parse_plist(&transform).map_err(|e| e.to_string())?
            } else {
                Affine::IDENTITY
            };

            // Glyphs 3 gives us {angle, pos, scale, slant}. Glyphs 2 gives us the standard 2x3 matrix.
            // The matrix is more general and less ambiguous (what order do you apply the angle, pos, scale, slant?)
            // so convert Glyphs 3 to that. Order based on saving the same transformed component as
            // Glyphs 2 and Glyphs 3 then trying to convert one to the other.
            if !from.pos.is_empty() {
                if from.pos.len() != 2 {
                    return Err(format!("Bad pos: {:?}", from.pos));
                }
                transform *= Affine::translate((from.pos[0], from.pos[1]));
            }
            if !from.slant.is_empty() {
                if from.slant.len() != 2 {
                    return Err(format!("Bad slant: {:?}", from.slant));
                }
                // Glyphs stores slant as angles in degrees; Affine::skew wants the
                // shear factors, i.e. the tangent of those angles.
                transform *= Affine::skew(
                    from.slant[0].to_radians().tan(),
                    from.slant[1].to_radians().tan(),
                );
            }
            if let Some(angle) = from.angle {
                transform *= normalized_rotation(angle);
            }
            if !from.scale.is_empty() {
                if from.scale.len() != 2 {
                    return Err(format!("Bad scale: {:?}", from.scale));
                }
                transform *= Affine::scale_non_uniform(from.scale[0], from.scale[1]);
            }
            if from.traverse_anchors == Some(false) {
                log_once_warn!(
                    "{context}: component '{glyph_name}' does not traverse anchors, which is not supported; its anchors are propagated"
                );
            }

            Shape::Component(Component {
                name: glyph_name,
                transform,
                anchor: from.anchor,
                attributes,
                smart_component_values: from.piece,
                alignment: from.alignment,
            })
        } else {
            // no ref; presume it's a path
            let closed = from.closed.unwrap_or_default();
            let mut nodes = Vec::with_capacity(from.nodes.len());
            let mut tangents = Vec::new();
            for (i, raw) in from.nodes.iter().enumerate() {
                let spec = parse_node_token(&raw.token, i == 0 && !closed)
                    .map_err(|e| format!("node {i} at ({}, {}): {e}", raw.pt.x, raw.pt.y))?;
                if raw.has_hoi() {
                    log_once_warn!(
                        "{context}: higher-order interpolation (hoi) is not supported and was ignored"
                    );
                }
                if spec.tangent {
                    tangents.push(i);
                }
                nodes.push(Node {
                    pt: raw.pt,
                    node_type: spec.node_type,
                });
            }
            for idx in tangents {
                if !harmonize(&mut nodes, idx, closed) {
                    log::debug!(
                        "{context}: tangent node {idx} is not between two curves, keeping it in place"
                    );
                }
            }
            Shape::Path(Path {
                closed,
                nodes,
                attributes,
            })
        };
        Ok(Some(shape))
    }
}

/// Return [kurbo::Affine] rotation around angle (in degrees) with normalized sin/cos.
///
/// This ensures that for the four "cardinal" rotations (0, 90, 180, 270), the values
/// of sin(angle) and cos(angle) are rounded to *exactly* 0.0, +1.0 or -1.0, thus avoiding
/// very small values (e.g. 1.2246467991473532e-16) whose effect may be amplified as some
/// transformed point coordinates end up close to the 0.5 threshold before being rounded
/// to integer later in the build.
/// It matches the output of the fontTools' Transform.rotate() used by glyphsLib.
/// <https://github.com/fonttools/fonttools/blob/b7509b2/Lib/fontTools/misc/transform.py#L246-L258>
fn normalized_rotation(angle_deg: f64) -> Affine {
    const ROT_90: Affine = Affine::new([0.0, 1.0, -1.0, 0.0, 0.0, 0.0]);
    const ROT_180: Affine = Affine::new([-1.0, 0.0, 0.0, -1.0, 0.0, 0.0]);
    const ROT_270: Affine = Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, 0.0]);
    // Normalize angle to [0, 360)
    let normalized_angle = angle_deg.rem_euclid(360.0);

    match normalized_angle {
        0.0 => Affine::IDENTITY,
        90.0 => ROT_90,
        180.0 => ROT_180,
        270.0 => ROT_270,
        _ => Affine::rotate(angle_deg.to_radians()),
    }
}

fn map_and_push_if_present<T, U>(dest: &mut Vec<T>, src: Vec<U>, map: fn(U) -> T) {
    src.into_iter().map(map).for_each(|v| dest.push(v));
}

/// The indices of `shapes` in the order glyphsLib's `GSLayer._shapes` holds them.
///
/// glyphsLib fills `_shapes` in the order the keys appear in the file. A v3
/// layer has one interleaved `shapes` key, which is the order we store; a v2
/// layer has separate `components` and `paths` keys written alphabetically, so
/// there components come first, while we store paths first (see
/// [`RawLayer::build`]).
fn shapes_in_file_order(shapes: &[Shape], v2: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..shapes.len()).collect();
    if v2 {
        // stable: components first, each kind in its stored order
        order.sort_by_key(|idx| shapes[*idx].as_component().is_none());
    }
    order
}

/// Where a shape that isn't a smart component lands once a layer's smart
/// components are flattened: among the glyph's own paths, or among what
/// follows them.
#[derive(Clone, Copy)]
enum ShapeSlot {
    OwnPath(usize),
    Component(usize),
}

/// Point hints at the new index of their shape; `new_indices` is indexed by
/// the old one. Hints on a smart component (`None`) go with it, and hints
/// that don't index a shape at all are left alone.
fn reindex_hints(hints: &mut Vec<Hint>, new_indices: &[Option<usize>]) {
    hints.retain_mut(|hint| match new_indices.get(hint.shape_index) {
        Some(Some(idx)) => {
            hint.shape_index = *idx;
            true
        }
        Some(None) => false,
        None => true,
    });
}

impl RawLayer {
    /// A description of the layer for messages: its name, if it has one, and id
    fn describe(&self) -> String {
        if self.name.is_empty() {
            self.layer_id.clone()
        } else {
            format!("{} ({})", self.name, self.layer_id)
        }
    }

    /// `axis_defaults` resolves v4 `-` intermediate layer coordinates
    fn build(
        self,
        glyph_name: &str,
        format_version: FormatVersion,
        axis_defaults: &[OrderedFloat<f64>],
    ) -> Result<Layer, Error> {
        // we do what glyphsLib does:
        // https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577f4/Lib/glyphsLib/classes.py#L3662
        // which is apparently standard, in that if a field is missing it has
        // some implied default value? Although I don't know where these are
        // all documented, outside of glyphsLib.
        const DEFAULT_LAYER_WIDTH: f64 = 600.;
        let mut shapes = Vec::new();
        let layer = self.describe();

        // Glyphs v2 uses paths and components.
        //
        // NOTE: glyphsLib keeps one ordered `_shapes` list, filled in the order
        // the keys appear in the file, and a v2 layer's keys are written
        // alphabetically, so there `components` precedes `paths`. We keep the
        // opposite order because path indices are referenced by hints; the one
        // place where the file order is observable (decomposing a glyph that is
        // used as a smart component) asks for it explicitly, see
        // `ShapeOrder::AsInFile`.
        map_and_push_if_present(&mut shapes, self.paths, Shape::Path);
        map_and_push_if_present(&mut shapes, self.components, Shape::Component);

        // Glyphs v3 uses shapes for both
        let context = format!("glyph '{glyph_name}' layer '{layer}'");
        for raw_shape in self.shapes {
            if let Some(shape) =
                raw_shape
                    .build(format_version, &context)
                    .map_err(|issue| Error::BadLayer {
                        glyph: glyph_name.into(),
                        layer: layer.clone(),
                        issue,
                    })?
            {
                shapes.push(shape);
            }
        }

        let anchors = self
            .anchors
            .into_iter()
            .map(|ra| {
                let pos = if let Some(pos) = ra.pos {
                    pos
                } else if let Some(raw) = ra.position {
                    Point::parse_plist(&raw).unwrap()
                } else {
                    Point::ZERO
                };
                Anchor { name: ra.name, pos }
            })
            .collect();

        let mut attributes = self.attributes;
        for (i, coord) in attributes.coordinates.iter_mut().enumerate() {
            if coord.is_nan() {
                *coord = *axis_defaults.get(i).ok_or_else(|| Error::BadLayer {
                    glyph: glyph_name.into(),
                    layer: layer.clone(),
                    issue: format!("coordinate {i} is '-' but there is no axis {i}"),
                })?;
            }
        }
        // convert v2 bracket layers (based on name) into AxisRule attrs
        if let Some(axis_rule) =
            AxisRule::from_layer_name(&self.name).filter(|_| format_version.is_v2())
        {
            assert!(
                attributes.axis_rules.is_empty(),
                "glyphs v2 does not use axisRules attr"
            );
            attributes.axis_rules.push(axis_rule);
        }
        let smart_component_positions = if format_version.is_v2() {
            self.user_data.part_selection
        } else {
            self.part_selection
        }
        .into_iter()
        .map(|(k, v)| match v {
            1 => Ok((k, AxisPole::Min)),
            2 => Ok((k, AxisPole::Max)),
            other => Err(Error::BadValue(format!(
                "expected only 1 or 2 in partSelection, found '{other}'"
            ))),
        })
        .collect::<Result<_, _>>()?;
        let hints = self
            .hints
            .iter()
            .map(RawHint::to_hint)
            .collect::<Result<_, _>>()?;
        Ok(Layer {
            layer_id: self.layer_id,
            associated_master_id: self.associated_master_id,
            width: self.width.unwrap_or(DEFAULT_LAYER_WIDTH.into()),
            vert_width: self.vert_width,
            vert_origin: self.vert_origin,
            shapes,
            anchors,
            attributes,
            smart_component_positions,
            hints,
            open_corners_erased: false,
        })
    }
}

/// Turn "reverse" bracket layers into ordinary ones, like Glyphs.app does.
///
/// In a reverse bracket setup, a master layer has axis rules itself, and one
/// of its alternate layers has blank axis rules, i.e. no bounds on any axis
/// (`[]` in the Glyphs UI):
/// <https://glyphsapp.com/learn/switching-shapes#reverse-bracket-layers>
///
/// Glyphs.app exports the blank alternate as the glyph's design at that
/// master, and the master layer as the alternate for its rules, so we swap
/// the two. Outside that setup, a blank alternate is not exported as a
/// substitution at all: it loses its axis rules, which leaves it an ordinary
/// non-master layer that we don't compile.
fn resolve_reverse_bracket_layers(layers: &mut [RawLayer]) {
    let is_master = |layer: &RawLayer| {
        layer.associated_master_id.is_none()
            || layer.associated_master_id.as_ref() == Some(&layer.layer_id)
    };
    let mut pairs = Vec::new();
    let mut ignored = Vec::new();
    for (i, master) in layers.iter().enumerate() {
        if !is_master(master) {
            continue;
        }
        let blank = layers
            .iter()
            .enumerate()
            .filter(|(_, layer)| {
                layer.is_blank_alternate()
                    && layer.associated_master_id.as_ref() == Some(&master.layer_id)
            })
            .map(|(j, _)| j)
            .collect::<Vec<_>>();
        match blank.as_slice() {
            [j] if master.has_bounded_axis_rules() => pairs.push((i, *j)),
            _ => ignored.extend(blank),
        }
    }
    for (i, j) in pairs {
        log::debug!(
            "using blank alternate layer '{}' as master '{}'",
            layers[j].layer_id,
            layers[i].layer_id
        );
        let master_id = layers[i].layer_id.clone();
        let blank_id = std::mem::replace(&mut layers[j].layer_id, master_id.clone());
        layers[j].associated_master_id = None;
        layers[j].attributes.axis_rules.clear();
        // the old master keeps its axis rules and becomes the alternate
        layers[i].layer_id = blank_id;
        layers[i].associated_master_id = Some(master_id);
        layers.swap(i, j);
    }
    for j in ignored {
        log::debug!("ignoring blank alternate layer '{}'", layers[j].layer_id);
        layers[j].attributes.axis_rules.clear();
    }
}

impl RawGlyph {
    /// Drop the layers that Glyphs 4 does not export.
    ///
    /// Those are layers marked inactive, and the master and alternate layers
    /// of inactive masters. Intermediate layers carry their full location, so
    /// those of an inactive master move to the default master instead.
    fn remove_inactive_layers(&mut self, inactive_masters: &HashSet<String>, default_master: &str) {
        let glyph = &self.glyphname;
        self.layers.retain_mut(|layer| {
            let is_master_layer = layer.associated_master_id.is_none()
                || layer.associated_master_id.as_ref() == Some(&layer.layer_id);
            let master_id = layer
                .associated_master_id
                .as_deref()
                .unwrap_or(&layer.layer_id);
            if inactive_masters.contains(master_id) {
                if is_master_layer || layer.attributes.coordinates.is_empty() {
                    return false;
                }
                layer.associated_master_id = Some(default_master.to_string());
            }
            if layer.active == Some(false) {
                if is_master_layer {
                    warn!(
                        "glyph '{glyph}': master layer '{}' is marked inactive; using it anyway",
                        layer.layer_id
                    );
                } else {
                    debug!(
                        "glyph '{glyph}': ignoring inactive layer '{}'",
                        layer.describe()
                    );
                    return false;
                }
            }
            true
        });
    }

    // we pass in the radix because it depends on the version, stored in the font struct
    fn build(
        mut self,
        format_version: FormatVersion,
        glyph_data: &GlyphData,
        axis_defaults: &[OrderedFloat<f64>],
    ) -> Result<Glyph, Error> {
        if !self.axes.is_empty() {
            return Err(Error::StructuralError(format!(
                "glyph '{}' has Smart Glyph axes, which are not supported",
                self.glyphname
            )));
        }
        if !format_version.is_v2() {
            resolve_reverse_bracket_layers(&mut self.layers);
        }
        let mut instances = Vec::new();
        let mut bracket_layers = Vec::new();
        for mut layer in self.layers {
            if layer.is_bracket_layer(format_version) {
                bracket_layers.push(layer.build(&self.glyphname, format_version, axis_defaults)?);
            } else if !layer.is_draft() {
                // it's possible for these to exist even if there's no
                // associated master id, in which case we don't care
                layer.attributes.axis_rules.clear();
                instances.push(layer.build(&self.glyphname, format_version, axis_defaults)?);
            }
        }
        // if category/subcategory were set in the source, we keep them;
        // otherwise we look them up based on the bundled GlyphData.
        // (we use this info later to determine GDEF categories, zero the width
        // on non-spacing marks, etc)
        fn parse_category<T>(s: Option<&str>, what: &str, glyph: &SmolStr) -> Option<T>
        where
            T: FromStr<Err = SmolStr>,
        {
            match s.filter(|s| !s.is_empty()).map(T::from_str).transpose() {
                Ok(x) => x,
                // if we don't know a category ignore it and we'll compute it later
                Err(err) => {
                    log::warn!("Unknown {what} '{err}' for glyph '{glyph}'");
                    None
                }
            }
        }

        let mut category = parse_category(self.category.as_deref(), "category", &self.glyphname);
        let mut sub_category =
            parse_category(self.sub_category.as_deref(), "subCategory", &self.glyphname);
        let mut production_name = self.production_name;
        // keep what the source said, before any GlyphData fallback below
        let source_info = SourceGlyphInfo {
            category: self.category.clone(),
            sub_category: self.sub_category.clone(),
            case: self.case,
        };

        // Whether the source explicitly set a non-empty category/subCategory. A value that
        // was set but not recognized parses to None (parse_category logs and drops it), so
        // we track "was set" separately to distinguish it from "absent". When the author
        // set a value, we don't let the name-based GlyphData lookup override it -- even if
        // we failed to parse it -- otherwise an underscore-named glyph explicitly marked as
        // e.g. `subCategory = <something fontc doesn't recognize>` silently reverts to being
        // guessed as a Ligature (breaking mark attachment).
        // https://github.com/googlefonts/fontc/issues/2055
        let category_was_set = self.category.as_deref().is_some_and(|s| !s.is_empty());
        let sub_category_was_set = self.sub_category.as_deref().is_some_and(|s| !s.is_empty());

        let codepoints = self
            .unicode
            .filter(|RawCodepoints(s)| !s.is_empty())
            .map(|RawCodepoints(s)| parse_codepoint_str(&s, format_version.codepoint_radix()))
            .unwrap_or_default();

        if (category.is_none() || sub_category.is_none() || production_name.is_none())
            && let Some(result) = glyph_data.query(&self.glyphname, Some(&codepoints))
        {
            // Only fall back to the looked-up value for fields the source left unset;
            // an explicitly-set value (even one we couldn't parse) is the author's intent.
            if !category_was_set {
                category = category.or(Some(result.category));
            }
            if !sub_category_was_set {
                sub_category = sub_category.or(result.subcategory);
            }
            production_name = production_name.or(result.production_name.map(Into::into));
        }

        let glyphs_app_info = glyph_data.glyphs_app_info(&self.glyphname, &codepoints);

        let part_settings = self
            .parts_settings
            .iter()
            .map(|raw| (raw.name.clone(), raw.bottom_value..=raw.top_value))
            .collect();

        Ok(Glyph {
            name: self.glyphname,
            export: self.export.unwrap_or(true),
            drawing_exports: self.export.unwrap_or(true),
            layers: instances,
            bracket_layers,
            left_kern: self.kern_left,
            right_kern: self.kern_right,
            unicode: codepoints,
            category,
            sub_category,
            glyphs_app_info,
            production_name,
            smart_component_axes: part_settings,
            source_info,
        })
    }
}

// https://github.com/googlefonts/glyphsLib/blob/044f19e4/Lib/glyphsLib/builder/constants.py#L231
#[rustfmt::skip]
static GLYPHS_TO_OPENTYPE_LANGUAGE_ID: &[(&str, i32)] = &[
    ("AFK", 0x0436), ("ARA", 0x0C01), ("ASM", 0x044D), ("AZE", 0x042C), ("BEL", 0x0423),
    ("BEN", 0x0845), ("BGR", 0x0402), ("BRE", 0x047E), ("CAT", 0x0403), ("CSY", 0x0405),
    ("DAN", 0x0406), ("DEU", 0x0407), ("ELL", 0x0408), ("ENG", 0x0409), ("ESP", 0x0C0A),
    ("ETI", 0x0425), ("EUQ", 0x042D), ("FIN", 0x040B), ("FLE", 0x0813), ("FOS", 0x0438),
    ("FRA", 0x040C), ("FRI", 0x0462), ("GRN", 0x046F), ("GUJ", 0x0447), ("HAU", 0x0468),
    ("HIN", 0x0439), ("HRV", 0x041A), ("HUN", 0x040E), ("HVE", 0x042B), ("IRI", 0x083C),
    ("ISL", 0x040F), ("ITA", 0x0410), ("IWR", 0x040D), ("JPN", 0x0411), ("KAN", 0x044B),
    ("KAT", 0x0437), ("KAZ", 0x043F), ("KHM", 0x0453), ("KOK", 0x0457), ("KOR", 0x0412), ("LAO", 0x0454),
    ("LSB", 0x082E), ("LTH", 0x0427), ("LVI", 0x0426), ("MAR", 0x044E), ("MKD", 0x042F),
    ("MLR", 0x044C), ("MLY", 0x043E), ("MNG", 0x0352), ("MOL", 0x0818), ("MTS", 0x043A), ("NEP", 0x0461),
    ("NLD", 0x0413), ("NOB", 0x0414), ("ORI", 0x0448), ("PAN", 0x0446), ("PAS", 0x0463),
    ("PLK", 0x0415), ("PTG", 0x0816), ("PTG-BR", 0x0416), ("RMS", 0x0417), ("ROM", 0x0418),
    ("RUS", 0x0419), ("SAN", 0x044F), ("SKY", 0x041B), ("SLV", 0x0424), ("SQI", 0x041C),
    ("SRB", 0x081A), ("SVE", 0x041D), ("TAM", 0x0449), ("TAT", 0x0444), ("TEL", 0x044A),
    ("THA", 0x041E), ("TIB", 0x0451), ("TRK", 0x041F), ("UKR", 0x0422), ("URD", 0x0420),
    ("USB", 0x042E), ("UYG", 0x0480), ("UZB", 0x0443), ("VIT", 0x042A), ("WEL", 0x0452),
    ("ZHH", 0x0C04), ("ZHS", 0x0804), ("ZHT", 0x0404),
    ("dflt", 0x0409),
];

/// Maps Glyphs language codes to OpenType language IDs
pub fn glyphs_to_opentype_lang_id(lang: &str) -> Option<u16> {
    GLYPHS_TO_OPENTYPE_LANGUAGE_ID
        .binary_search_by_key(&lang, |entry| entry.0)
        .ok()
        .map(|idx| GLYPHS_TO_OPENTYPE_LANGUAGE_ID[idx].1 as u16)
}

impl RawFeature {
    // https://github.com/googlefonts/glyphsLib/blob/24b4d340e4c82948ba121dcfe563c1450a8e69c9/Lib/glyphsLib/builder/features.py#L43
    fn autostr(&self) -> &str {
        match self.automatic {
            Some(1) => "# automatic\n",
            _ => "",
        }
    }

    fn name(&self) -> Result<&str, Error> {
        self.name
            .as_deref()
            .or(self.tag.as_deref())
            .ok_or_else(|| Error::StructuralError(format!("{self:?} missing name and tag")))
    }

    fn disabled(&self) -> bool {
        self.disabled == Some(1)
    }

    /// Some glyphs sources store stylistic set names in the 'note' field
    ///
    /// See the little sidebar item here:
    /// <https://glyphsapp.com/learn/stylistic-sets#g-names-for-stylistic-sets>
    fn legacy_name_record_maybe(&self) -> Option<String> {
        let first_line = self.notes.as_deref()?.lines().next()?;
        let name = first_line.strip_prefix("Name:")?.trim();
        if name.is_empty() {
            None
        } else {
            let name = escape_fea_string(name);
            Some(format!("name 3 1 0x409 \"{name}\";"))
        }
    }

    // https://github.com/googlefonts/glyphsLib/blob/24b4d340e4c82948ba121dcfe563c1450a8e69c9/Lib/glyphsLib/builder/features.py#L134
    fn feature_names(&self) -> String {
        let labels = self
            .labels
            .iter()
            .filter_map(|label| label.to_fea())
            .chain(self.legacy_name_record_maybe())
            .collect::<Vec<_>>()
            .join("\n");
        if labels.is_empty() {
            Default::default()
        } else {
            format!("featureNames {{\n{labels}\n}};\n")
        }
    }

    // https://github.com/googlefonts/glyphsLib/blob/24b4d340e4c82948ba121dcfe563c1450a8e69c9/Lib/glyphsLib/builder/features.py#L90
    fn prefix_to_feature(&self) -> Result<FeatureSnippet, Error> {
        let name = self.name.as_deref().unwrap_or_default();
        let code = format!("# Prefix: {}\n{}{}", name, self.autostr(), self.code);
        Ok(FeatureSnippet::new(
            FeatureKind::Prefix(name.into()),
            code,
            self.disabled(),
            self.automatic == Some(1),
        ))
    }

    // https://github.com/googlefonts/glyphsLib/blob/24b4d340e4c82948ba121dcfe563c1450a8e69c9/Lib/glyphsLib/builder/features.py#L101
    fn class_to_feature(&self) -> Result<FeatureSnippet, Error> {
        let name = self.name()?;
        let code = format!(
            "{}{}{name} = [ {}\n];",
            self.autostr(),
            if name.starts_with('@') { "" } else { "@" },
            self.code
        );
        Ok(FeatureSnippet::new(
            FeatureKind::Class,
            code,
            self.disabled(),
            self.automatic == Some(1),
        ))
    }

    // https://github.com/googlefonts/glyphsLib/blob/24b4d340e4c82948ba121dcfe563c1450a8e69c9/Lib/glyphsLib/builder/features.py#L113
    fn raw_feature_to_feature(&self) -> Result<FeatureSnippet, Error> {
        let name = self.name()?;
        let insert_mark = self.insert_mark_if_manual_kern_feature();
        let code = format!(
            "feature {name} {{\n{}{}{}{insert_mark}\n}} {name};",
            self.autostr(),
            self.feature_names(),
            self.code
        );
        Ok(FeatureSnippet::new(
            FeatureKind::Feature(name.into()),
            code,
            self.disabled(),
            self.automatic == Some(1),
        ))
    }

    //https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577f4/Lib/glyphsLib/builder/features.py#L180
    fn insert_mark_if_manual_kern_feature(&self) -> &str {
        if self.name().unwrap_or_default() == "kern"
            && self.automatic != Some(1)
            && !self.code.contains("# Automatic Code")
        {
            "# Automatic Code\n"
        } else {
            ""
        }
    }
}

impl RawNameValue {
    fn to_fea(&self) -> Option<String> {
        if self.value.is_empty() {
            // skip empty names:
            // https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577f/Lib/glyphsLib/builder/features.py#L155
            return None;
        }

        let Some(language_id) = glyphs_to_opentype_lang_id(&self.language) else {
            warn!("Unknown feature label language: {}", self.language);
            return None;
        };
        let name = escape_fea_string(&self.value);
        Some(format!("  name 3 1 0x{language_id:04X} \"{name}\";"))
    }
}

/// Escape `\` and `"` for use in a FEA name string.
///
/// The backslash is escaped first, so the escapes we add aren't escaped again.
/// This matches what glyphsLib does.
fn escape_fea_string(s: &str) -> String {
    s.replace('\\', "\\005c").replace('"', "\\0022")
}

/// <https://github.com/googlefonts/glyphsLib/blob/6f243c1f732ea1092717918d0328f3b5303ffe56/Lib/glyphsLib/classes.py#L220-L249>
fn lookup_class_value(axis_tag: &str, user_class: &str) -> Option<u16> {
    let user_class = match user_class {
        value if !value.is_empty() => {
            let mut value = value.to_ascii_lowercase();
            value.retain(|c| c != ' ');
            value
        }
        _ => String::from(""),
    };
    match (axis_tag, user_class.as_str()) {
        ("wght", "thin") => Some(100),
        ("wght", "extralight" | "ultralight") => Some(200),
        ("wght", "light") => Some(300),
        ("wght", "" | "normal" | "regular") => Some(400),
        ("wght", "medium") => Some(500),
        ("wght", "demibold" | "semibold") => Some(600),
        ("wght", "bold") => Some(700),
        ("wght", "ultrabold" | "extrabold") => Some(800),
        ("wght", "black" | "heavy") => Some(900),
        ("wdth", "ultracondensed") => Some(1),
        ("wdth", "extracondensed") => Some(2),
        ("wdth", "condensed") => Some(3),
        ("wdth", "semicondensed") => Some(4),
        ("wdth", "" | "medium(normal)") => Some(5),
        ("wdth", "semiexpanded") => Some(6),
        ("wdth", "expanded") => Some(7),
        ("wdth", "extraexpanded") => Some(8),
        ("wdth", "ultraexpanded") => Some(9),
        _ => {
            warn!("Unrecognized ('{axis_tag}', '{user_class}')");
            None
        }
    }
}

fn add_mapping_if_new(
    axis_mappings: &mut BTreeMap<String, AxisUserToDesignMap>,
    axes: &[Axis],
    axis_tag: &str,
    axes_values: &[OrderedFloat<f64>],
    value: f64,
) {
    let Some(idx) = axes.iter().position(|a| a.tag == axis_tag) else {
        return;
    };
    let axis = &axes[idx];
    let Some(design) = axes_values.get(idx) else {
        return;
    };

    axis_mappings
        .entry(axis.name.clone())
        .or_default()
        .add_if_new(value.into(), *design);
}

impl Instance {
    /// Glyphs 2 instances have fun fields.
    ///
    /// Mappings based on
    /// <https://github.com/googlefonts/glyphsLib/blob/6f243c1f732ea1092717918d0328f3b5303ffe56/Lib/glyphsLib/classes.py#L3451>
    ///
    /// `classes_name_user_locations` says whether the instance's weightClass and
    /// widthClass also name its user location on the Weight and Width axes; see
    /// the caller for when they do.
    fn new(
        axes: &[Axis],
        value: &mut RawInstance,
        masters_have_axis_locations: bool,
        classes_name_user_locations: bool,
    ) -> Result<Self, Error> {
        let active = value.is_active();
        let mut axis_mappings: BTreeMap<String, AxisUserToDesignMap> = BTreeMap::new();

        // Instances can also have "Axis Location" custom parameters, complementing the ones
        // from the masters: https://github.com/googlefonts/fontc/issues/918
        let mut tags_done = BTreeSet::new();
        for axis_location in value
            .custom_parameters
            .take_axis_locations()
            .unwrap_or_default()
        {
            let Some(axis_index) = axis_index(axes, |a| a.name == axis_location.axis_name) else {
                log_once_warn!(
                    "{} instance's 'Axis Location' includes axis {:?} not included in font",
                    value.name,
                    axis_location.axis_name
                );
                continue;
            };
            let user = axis_location.location;
            let design = value.axes_values[axis_index];

            axis_mappings
                .entry(axis_location.axis_name.clone())
                .or_default()
                .add_if_new(user, design);

            tags_done.insert(axes[axis_index].tag.as_str());
        }

        // For non-wght without an "Axis Location" CP, the user
        // location defaults to the design location (identity mapping), matching
        // glyphsLib's AxisDefinition.get_user_loc() behavior:
        // https://github.com/googlefonts/glyphsLib/blob/75c07d42/Lib/glyphsLib/builder/axes.py#L403-L405
        // When the masters have "Axis Location", glyphsLib only reads the instances'
        // own (`cp_only=True`), so we don't guess here either.
        for (i, axis) in axes.iter().enumerate() {
            if tags_done.contains(axis.tag.as_str()) {
                continue;
            }
            if axis.tag == "wght" || axis.tag == "wdth" || masters_have_axis_locations {
                continue;
            }
            if let Some(&design) = value.axes_values.get(i) {
                axis_mappings
                    .entry(axis.name.clone())
                    .or_default()
                    .add_if_new(design, design);
            }
        }

        // only infer legacy mappings when the caller says the classes are locations
        if classes_name_user_locations && !tags_done.contains("wght") {
            // OS/2 weight_class corresponds to 'wght' axis user-space value
            add_mapping_if_new(
                &mut axis_mappings,
                axes,
                "wght",
                &value.axes_values,
                value
                    .weight_class
                    .as_ref()
                    .map(|v| f64::from_str(v).unwrap())
                    .unwrap_or(400.0),
            );
        }

        if classes_name_user_locations && !tags_done.contains("wdth") {
            // OS/2 width_class gets mapped to 'wdth' percent scale, see:
            // https://github.com/googlefonts/glyphsLib/blob/7041311e/Lib/glyphsLib/builder/constants.py#L222
            add_mapping_if_new(
                &mut axis_mappings,
                axes,
                "wdth",
                value.axes_values.as_ref(),
                value
                    .width_class
                    .as_ref()
                    .map(|v| match WidthClass::try_from(u16::from_str(v).unwrap()) {
                        Ok(width_class) => width_class.to_percent(),
                        Err(err) => {
                            warn!("{err}");
                            100.0
                        }
                    })
                    .unwrap_or(100.0),
            );
        }

        let weight_class = value
            .weight_class
            .as_ref()
            .and_then(|value| value.parse().ok());
        let width_class = value
            .width_class
            .as_ref()
            .and_then(|value| value.parse().ok());

        Ok(Instance {
            name: value.name.clone(),
            active,
            link_style: value.link_style.clone(),
            weight_class,
            width_class,
            is_bold: value.is_bold.unwrap_or_default(),
            is_italic: value.is_italic.unwrap_or_default(),
            type_: value
                .type_
                .as_ref()
                .map(|v| v.as_str().into())
                .unwrap_or(InstanceType::Single),
            axis_mappings,
            axes_values: value.axes_values.clone(),
            properties: value.properties.clone(),
            custom_parameters: value.custom_parameters.to_custom_params()?,
        })
    }

    pub fn family_name(&self) -> Option<&str> {
        self.properties
            .iter()
            .find(|raw| raw.key == "familyNames")
            .and_then(RawName::get_value)
    }

    pub fn default_names(&self) -> impl Iterator<Item = (&str, &str)> {
        self.properties
            .iter()
            .filter_map(|name| name.get_value().map(|value| (name.key.as_str(), value)))
    }

    pub fn get_default_name(&self, key: &str) -> Option<&str> {
        self.default_names()
            .find_map(|(name, value)| (name == key).then_some(value))
    }

    /// Whether the instance has a property under this key, in any language.
    pub fn has_property(&self, key: &str) -> bool {
        self.properties.iter().any(|name| name.key == key)
    }

    /// Iterate over the instance's localized name entries, as
    /// (property key, language code, value); the default languages
    /// ("dflt", "default", "ENG") are excluded.
    pub fn localized_names(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.properties.iter().flat_map(|name| {
            name.localized_values()
                .filter(|(lang, _)| !matches!(*lang, "dflt" | "default" | "ENG"))
                .map(move |(lang, value)| (name.key.as_str(), lang, value))
        })
    }

    /// Get the optional postscript name to use for the `fvar` named instance.
    pub fn postscript_name(&self) -> Option<&str> {
        // https://handbook.glyphsapp.com/custom-parameter-descriptions/
        // https://github.com/googlefonts/glyphsLib/blob/7a8f643a711ffb9d351d037425a7eb60759e6219/Lib/glyphsLib/builder/instances.py#L118-L121
        ["variablePostscriptFontName", "postscriptFontName"]
            .iter()
            .find_map(|key| {
                self.properties
                    .iter()
                    .find(|raw| raw.key == *key)
                    .and_then(RawName::get_value)
            })
    }
}

/// Glyphs appears to use code page identifiers rather than bits
///
/// <https://learn.microsoft.com/en-us/typography/opentype/spec/os2#ulcodepagerange>
fn codepage_range_bit(codepage: u32) -> Result<u32, Error> {
    Ok(match codepage {
        1252 => 0,  // Latin 1
        1250 => 1,  // Latin 2: Eastern Europe
        1251 => 2,  // Cyrillic
        1253 => 3,  // Greek
        1254 => 4,  // Turkish
        1255 => 5,  // Hebrew
        1256 => 6,  // Arabic
        1257 => 7,  // Windows Baltic
        1258 => 8,  // Vietnamese
        874 => 16,  // Thai
        932 => 17,  // JIS/Japan
        936 => 18,  // Chinese: Simplified PRC and Singapore
        949 => 19,  // Korean Wansung
        950 => 20,  // Chinese: Traditional Taiwan and Hong Kong SAR
        1361 => 21, // Korean Johab
        869 => 48,  // IBM Greek
        866 => 49,  // MS-DOS Russian
        865 => 50,  // MS-DOS Nordic
        864 => 51,  // Arabic
        863 => 52,  //	MS-DOS Canadian French
        862 => 53,  //		Hebrew
        861 => 54,  //		MS-DOS Icelandic
        860 => 55,  //		MS-DOS Portuguese
        857 => 56,  //		IBM Turkish
        855 => 57,  //	IBM Cyrillic; primarily Russian
        852 => 58,  //		Latin 2
        775 => 59,  //		MS-DOS Baltic
        737 => 60,  //	Greek; former 437 G
        708 => 61,  //	Arabic; ASMO 708
        850 => 62,  //	WE/Latin 1
        437 => 63,  //	US

        v if v < 64 => v, // an actual bit
        _ => return Err(Error::InvalidCodePage(codepage)),
    })
}

fn update_names(all_names: &mut BTreeMap<String, Vec<(String, String)>>, raw_names: &[RawName]) {
    for name in raw_names {
        // Collect ALL language values into IndexMap to deduplicate (last occurrence wins)
        // while preserving insertion order. This is critical for the fallback behavior:
        // when there's no dflt/default/ENG, the FIRST entry becomes the English fallback,
        // see `return list(self._localized_values.values())[0]` in glyphsLib:
        // https://github.com/googlefonts/glyphsLib/blob/f90e406/Lib/glyphsLib/classes.py#L3162
        let mut lang_map: IndexMap<String, String> = IndexMap::new();

        // Handle old-style single value (v2 format); we treat as dflt
        if let Some(value) = &name.value {
            lang_map.insert("dflt".to_string(), value.clone());
        }

        // Handle new-style localized values (v3 format)
        for (lang, val) in name.localized_values() {
            lang_map.insert(lang.to_string(), val.to_string());
        }

        if !lang_map.is_empty() {
            let values: Vec<_> = lang_map.into_iter().collect();
            all_names.insert(name.key.clone(), values);
        }
    }
}

impl TryFrom<RawFont> for Font {
    type Error = Error;

    fn try_from(from: RawFont) -> Result<Self, Self::Error> {
        Font::from_raw(from, &GlyphData::default())
    }
}

impl Font {
    /// Build a font from its raw form, using `glyph_data` to fill in glyph
    /// categories and production names the source doesn't set.
    fn from_raw(mut from: RawFont, glyph_data: &GlyphData) -> Result<Self, Error> {
        let mut inactive_masters = HashSet::new();
        let declares_axes;
        if from.format_version.is_v2() {
            // Ask before v2_to_v3 consumes the "Axes" parameter
            declares_axes = from.declares_axes();
            from.v2_to_v3()?;
        } else {
            inactive_masters = from.v4_to_v3()?;
            // Ask after v4_to_v3 has given a v4 axis its name
            declares_axes = from.declares_axes();
            // <https://github.com/googlefonts/fontc/issues/1029>
            from.v2_to_v3_names()?;
        }
        from.default_master_names();
        from.normalize_instance_classes()?;

        // originally glyphsLib would infer wght/wdth mappings from the instance weight/width classes;
        // then, a new "Axis Location" custom parameter was defined for both masters and instances;
        // when (all) masters use the latter, only explicit "Axis Location" parameters get used from
        // instances, and the legacy heuristic for wght/wdth is disabled, so we need to keep track
        // of this when building instance axis mappings:
        // https://github.com/googlefonts/glyphsLib/blob/7a8f643a/Lib/glyphsLib/builder/axes.py#L225-L227
        let masters_have_axis_locations = from
            .font_master
            .iter()
            .all(|master| master.custom_parameters.contains("Axis Location"));
        // That heuristic is glyphsLib's, and only a Glyphs 2 source gets it here. Glyphs
        // itself reads a Glyphs 3 or 4 source's user space off "Axis Location" and "Axis
        // Mappings" alone: without them user == design, and an instance's weightClass and
        // widthClass are nothing but its OS/2 usWeightClass and usWidthClass. glyphsLib's
        // reading turns a source whose one exporting instance is a Medium at weightClass
        // 500 into a Weight axis pinned to user 500 that none of the masters sit on, which
        // Glyphs exports as an ordinary 400-700 axis with no avar.
        let classes_name_user_locations =
            from.format_version.is_v2() && !masters_have_axis_locations;

        // Variable instances can carry "Variable Font Origin" too, so this comes
        // before the instances are built.
        let default_master_idx = default_master_idx(&mut from);

        let instances: Vec<_> = from
            .instances
            .iter_mut()
            .map(|ri| {
                Instance::new(
                    &from.axes,
                    ri,
                    masters_have_axis_locations,
                    classes_name_user_locations,
                )
            })
            .collect::<Result<Vec<_>, Error>>()?;

        // parameters like "Axis Location", "Axis Mappings" and "Variable Font Origin" are
        // handled separately from to_custom_params() and need to be taken before the latter
        // is called, to avoid spurious "unknown custom parameter" warnings
        // https://github.com/googlefonts/fontc/issues/1682
        let axis_mappings = UserToDesignMapping::new(&mut from, &instances, default_master_idx);

        let mut custom_parameters = from.custom_parameters.to_custom_params()?;

        let glyph_order = make_glyph_order(&from.glyphs, custom_parameters.glyph_order.take())?;

        let (axis_defaults, default_master_id) = from
            .font_master
            .get(default_master_idx)
            .map(|m| (m.axes_values.clone(), m.id.clone()))
            .unwrap_or_default();
        let master_ids: HashSet<_> = from.font_master.iter().map(|m| m.id.as_str()).collect();
        let mut glyphs = BTreeMap::new();
        for mut raw_glyph in from.glyphs.into_iter() {
            // Glyphs 4: drop what inactive masters and layers contribute. This
            // re-homes the intermediate layers of an inactive master, so it
            // comes before the dangling-layer filter.
            raw_glyph.remove_inactive_layers(&inactive_masters, &default_master_id);
            // Like glyphsLib, ignore dangling layers (e.g. copied from another font).
            // Filter before processing special layers or instantiating components.
            // https://github.com/googlefonts/fontc/issues/2293
            raw_glyph.layers.retain(|layer| {
                master_ids.contains(layer.layer_id.as_str())
                    || layer
                        .associated_master_id
                        .as_deref()
                        .is_some_and(|id| master_ids.contains(id))
            });
            let mut glyph = raw_glyph.build(from.format_version, glyph_data, &axis_defaults)?;
            // v2 bracket layers can only reference a single axis position (on the
            // first axis in the font) so we add empty axis rules for any other
            // axes.
            for layer in glyph.bracket_layers.iter_mut() {
                layer
                    .attributes
                    .axis_rules
                    .resize(from.axes.len(), Default::default());
            }
            glyphs.insert(glyph.name.clone(), glyph);
        }
        // Glyphs.app 4 gives some multi-suffix glyphs another glyph's values
        let parents: Vec<_> = glyphs
            .keys()
            .filter_map(|name| {
                let parent = glyphs_app_parent(name)?;
                let values = match glyphs.get(parent) {
                    Some(glyph) => glyph.glyphs_app_values(),
                    None => glyph_data.glyphs_app_info(parent, &[]),
                };
                Some((name.clone(), values))
            })
            .collect();
        for (name, values) in parents {
            if let Some(glyph) = glyphs.get_mut(&name) {
                glyph.glyphs_app_info = values;
            }
        }

        if let Some(feature) = from
            .classes
            .iter()
            .chain(&from.feature_prefixes)
            .chain(&from.features)
            .find(|f| f.file.is_some())
        {
            return Err(Error::StructuralError(format!(
                "feature code for '{}' is in a file, which is only possible in a .glyphspackage",
                feature.name().unwrap_or_default()
            )));
        }
        let mut features = Vec::new();
        for class in &from.classes {
            features.push(class.class_to_feature()?);
        }
        for prefix in &from.feature_prefixes {
            features.push(prefix.prefix_to_feature()?);
        }
        for feature in &from.features {
            features.push(feature.raw_feature_to_feature()?);
        }

        let units_per_em = from.units_per_em.ok_or(Error::NoUnitsPerEm)?;
        let units_per_em = units_per_em.try_into().map_err(Error::InvalidUpem)?;

        let mut all_names = BTreeMap::new();
        update_names(&mut all_names, &from.properties);
        for instance in &instances {
            if instance.active
                && instance.type_ == InstanceType::Variable
                    // glyphsLib has instance.familyName return the root familyName
                    // if it has no other value; we just unwrap_or_true here
                    // https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577/Lib/glyphsLib/classes.py#L3272
                && instance.family_name().map(|name| name == from.family_name.as_str()).unwrap_or(true)
            {
                update_names(&mut all_names, &instance.properties);
            }
        }
        // Insert RawFont.family_name as the default familyNames where downstream code
        // expects to find it
        let family_names = all_names
            .entry("familyNames".into())
            .or_insert_with(Vec::new);
        family_names.retain(|(lang, _)| lang != "dflt");
        family_names.insert(0, ("dflt".to_string(), from.family_name.clone()));

        let metric_names: BTreeMap<usize, String> = from
            .metrics
            .iter()
            .enumerate()
            .map(|(idx, metric)| (idx, metric.key()))
            .collect();
        // Alignment zones are read off the metrics *by position*, so unlike
        // `metric_names` this keeps every entry — several metrics can share a
        // name (or have none at all) and each still owns a zone.
        let metric_is_italic_angle: Vec<bool> = from
            .metrics
            .iter()
            .map(|metric| metric.type_ == "italic angle")
            .collect();

        let master_ids_to_names: IndexMap<_, _> = from
            .font_master
            .iter()
            .map(|m| (m.id.clone(), m.name.clone()))
            .collect();

        let masters = from
            .font_master
            .into_iter()
            .map(|m| {
                let custom_parameters = m.custom_parameters.to_custom_params()?;
                let metrics_source_id =
                    resolve_metrics_source_id(&custom_parameters, &master_ids_to_names);
                // v2 masters carry stems directly; in v3 the font defines
                // named stems and each master carries values for them, like
                // glyphsLib's GSFontMaster.horizontalStems/verticalStems
                let (horizontal_stems, vertical_stems) =
                    if !m.horizontal_stems.is_empty() || !m.vertical_stems.is_empty() {
                        (m.horizontal_stems, m.vertical_stems)
                    } else {
                        let mut h = Vec::new();
                        let mut v = Vec::new();
                        for (stem, value) in from.stems.iter().zip(m.stem_values.iter()) {
                            if stem.horizontal == Some(1) {
                                h.push(*value);
                            } else {
                                v.push(*value);
                            }
                        }
                        (h, v)
                    };
                // glyphsLib's `GSFontMaster.alignmentZones` walks the font's
                // metrics by index, skipping the italic angle and any metric
                // with no overshoot; it never keys them by name, so metrics
                // that share one (BadeenDisplay has three unnamed ones) each
                // keep their zone.
                let derived_zones: Vec<_> = m
                    .metric_values
                    .iter()
                    .enumerate()
                    .filter(|(idx, value)| {
                        !metric_is_italic_angle.get(*idx).copied().unwrap_or(false)
                            && value.over.is_some_and(|over| over != 0.0)
                    })
                    .map(|(_, value)| (value.pos.unwrap_or_default(), value.over.unwrap()))
                    .collect();
                let metric_values: BTreeMap<String, MetricValue> = m
                    .metric_values
                    .into_iter()
                    .enumerate()
                    .filter_map(|(idx, value)| {
                        metric_names.get(&idx).map(|name| (name.clone(), value))
                    })
                    .fold(BTreeMap::new(), |mut acc, (name, value)| {
                        // only insert a metric if one with the same name hasn't been added
                        // yet; matches glyphsLib's behavior where the first duplicate wins
                        // https://github.com/googlefonts/fontc/issues/1269
                        acc.entry(name).or_insert(value.into());
                        acc
                    });
                // Glyphs 2 states its zones outright and blue values are built
                // from exactly that list, duplicates and zero-height zones
                // included; folding them into metric overshoots (which is all
                // `metric_values` can hold) loses both. Glyphs 3 has no such
                // list, so there the zones *are* the metric overshoots.
                let alignment_zones = if !m.alignment_zones.is_empty() {
                    m.alignment_zones
                        .iter()
                        .filter_map(|zone| {
                            parse_alignment_zone(zone).or_else(|| {
                                warn!("Confusing alignment zone '{zone}', skipping");
                                None
                            })
                        })
                        .collect()
                } else {
                    derived_zones
                };
                // stored sorted so that a Glyphs 2 source and the Glyphs 3
                // version of the same font agree; every consumer sorts anyway
                let mut alignment_zones: Vec<_> = alignment_zones;
                alignment_zones.sort();

                Ok(FontMaster {
                    id: m.id,
                    name: m.name.unwrap_or_default(),
                    axes_values: m.axes_values,
                    metric_values,
                    alignment_zones,
                    number_values: from
                        .numbers
                        .iter()
                        .zip(m.number_values.iter())
                        .map(|(k, v)| (k.name.clone(), *v))
                        .collect(),
                    custom_parameters,
                    user_data: m.user_data,
                    metrics_source_id,
                    horizontal_stems,
                    vertical_stems,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;

        let virtual_masters = custom_parameters.virtual_masters.take().unwrap_or_default();
        let mut font = Font {
            format_version: from.format_version,
            units_per_em,
            axes: from.axes,
            declares_axes,
            masters,
            default_master_idx,
            glyphs,
            glyph_order,
            axis_mappings,
            virtual_masters,
            features,
            all_names,
            instances,
            version_major: from.versionMajor.unwrap_or(1) as i32,
            version_minor: from.versionMinor.unwrap_or_default() as u32,
            date: from.date,
            kerning_ltr: from.kerning_LTR,
            kerning_rtl: from.kerning_RTL,
            custom_parameters,
            user_data: from.user_data,
        };
        font.apply_default_master_feature_replacements();
        Ok(font)
    }
}

fn variable_instance_for<'a>(instances: &'a [Instance], name: &str) -> Option<&'a Instance> {
    instances
        .iter()
        .find(|i| i.active && i.type_ == InstanceType::Variable && i.name == name)
}

impl Font {
    pub fn load_from_string(data: &str) -> Result<Font, Error> {
        let raw_font = RawFont::load_from_string(data)?;
        let mut font = Font::try_from(raw_font)?;
        font.preprocess()?;
        Ok(font)
    }

    pub fn load(glyphs_file: &path::Path) -> Result<Font, Error> {
        let mut font = Self::load_raw(glyphs_file)?;
        font.preprocess()?;
        Ok(font)
    }

    /// Load a font, using `glyph_data` (e.g. with user-provided GlyphData.xml
    /// overrides) in place of the bundled glyph data.
    pub fn load_with_glyph_data(
        glyphs_file: &path::Path,
        glyph_data: &GlyphData,
    ) -> Result<Font, Error> {
        let raw_font = RawFont::load(glyphs_file)?;
        let mut font = Font::from_raw(raw_font, glyph_data)?;
        font.preprocess()?;
        Ok(font)
    }

    pub fn color_palettes(&self) -> Option<&Vec<Vec<Color>>> {
        self.default_master()
            .custom_parameters
            .color_palettes
            .as_ref()
            .or(self.custom_parameters.color_palettes.as_ref())
    }

    pub fn default_palette(&self) -> Option<&[Color]> {
        self.color_palettes().map(|p| p[0].as_slice())
    }

    fn preprocess(&mut self) -> Result<(), Error> {
        // Anchor propagation now happens in fontir as a compilation flag.
        // Preprocessing disabled - anchor propagation now happens in IR.
        // The PROPAGATE_ANCHORS flag controls this behavior.
        // See fontir/src/propagate_anchors.rs and fontir/src/glyph.rs
        //
        // The two-phase GDEF categories approach breaks the circular dependency:
        // - Preliminary categories (computed WITHOUT anchor inspection) are used for propagation
        // - Final categories (computed AFTER propagation WITH anchor inspection) are used for GDEF table
        // if any glyphs reference smart components, convert them to outlines.
        // (see https://glyphsapp.com/learn/smart-components)
        self.instantiate_all_smart_components()?;

        // if any glyphs have corner component hints, insert them into the paths
        self.insert_all_corner_components()
    }

    /// Returns a list of all glyphs, sorted by component depth.
    ///
    /// This is also used for bracket layers.
    pub(crate) fn depth_sorted_composite_glyphs(&self) -> Vec<SmolStr> {
        fontdrasil::util::depth_sorted_composite_glyphs(&self.glyphs)
    }

    /// If a glyph has components that have alternate layers, copy the layer
    /// locations into the glyph, so that a variable font swaps in their
    /// alternates in the composite as well.
    ///
    /// This isn't done when loading the font: a static font applies its
    /// alternate layers instead (see [`Self::apply_alternate_layers`]), and the
    /// copies would only get in the way there.
    // https://github.com/googlefonts/glyphsLib/blob/c4db6b981d/Lib/glyphsLib/builder/bracket_layers.py#L176
    pub fn align_bracket_layers(&mut self) {
        // python does this recursively but we'll presort instead
        let todo = self.depth_sorted_composite_glyphs();

        for name in &todo {
            let mut needed = IndexMap::new();
            let glyph = self.glyphs.get(name).unwrap();
            let my_bracket_layers = glyph
                .bracket_layers
                .iter()
                .map(|l| l.bracket_info(&self.axes))
                .collect::<IndexSet<_>>();
            for layer in &glyph.layers {
                for comp in layer.components() {
                    let comp_glyph = self.glyphs.get(&comp.name).unwrap();

                    let comp_bracket_layers = comp_glyph
                        .bracket_layers
                        .iter()
                        .map(|l| l.bracket_info(&self.axes))
                        .collect::<IndexSet<_>>();
                    if comp_bracket_layers != my_bracket_layers {
                        let missing = comp_bracket_layers.difference(&my_bracket_layers);
                        needed
                            .entry(layer.layer_id.clone())
                            .or_insert(IndexSet::new())
                            .extend(missing.cloned());
                    }
                }
            }

            if needed.is_empty() {
                // all good, next glyph
                continue;
            }

            let mut new_layers = Vec::new();
            for (master, needed_brackets) in needed {
                let master_name = self
                    .masters
                    .iter()
                    .find_map(|m| (m.id == master).then_some(m.name.as_str()))
                    .unwrap_or(master.as_str());
                if !my_bracket_layers.is_empty() {
                    log::warn!(
                        "Glyph {name} in master {master_name} has different bracket layers \
                        than its components. This is not supported, so some bracket layers \
                        will not be applied. Consider fixing the source instead."
                    );
                }

                let base_layer = glyph.layers.iter().find(|l| l.layer_id == master).unwrap();
                for box_ in needed_brackets {
                    log::debug!("synthesized layer {box_:?} in master {master_name} for '{name}'",);
                    let new_layer = synthesize_bracket_layer(base_layer, box_, &self.axes);
                    new_layers.push(new_layer);
                }
            }

            // match glyphsLib sorting: https://github.com/googlefonts/glyphsLib/blob/d42d3b15/Lib/glyphsLib/builder/transformations/align_alternate_layers.py#L79
            new_layers.sort_by_cached_key(|l| l.axis_rules_sort_key());

            self.glyphs
                .get_mut(name)
                .unwrap()
                .bracket_layers
                .extend_from_slice(&new_layers);
        }
    }

    // smart components get converted into normal paths before IR.
    // see https://glyphsapp.com/learn/smart-components
    fn instantiate_all_smart_components(&mut self) -> Result<(), Error> {
        // find all the glyphs that include smart components
        let mut glyphs_with_smart_components = self
            .glyphs
            .values()
            .filter(|glyph| {
                glyph
                    .layers
                    .iter()
                    .flat_map(|layer| layer.components())
                    .any(|comp| {
                        // Check the referenced glyph's axes, not the component's
                        // values. Glyphs.app omits 'piece' when a smart component
                        // is newly placed without adjusting any slider (glyphsLib#1134).
                        self.glyphs
                            .get(&comp.name)
                            .map(|ref_glyph| !ref_glyph.smart_component_axes.is_empty())
                            .unwrap_or(false)
                    })
            })
            .cloned()
            .collect::<Vec<_>>();

        if glyphs_with_smart_components.is_empty() {
            return Ok(());
        }
        // then make sure we do everything depth-first, so that if any smart components
        // contain _other_ smart components, those are instantiated first.
        let depth_ranked = self
            .depth_sorted_composite_glyphs()
            .into_iter()
            .enumerate()
            .map(|(rank, name)| (name, rank))
            .collect::<HashMap<_, _>>();

        // glyphs in a component cycle have no depth; put them last and leave it
        // to fontir to report the cycle
        glyphs_with_smart_components
            .sort_by_key(|g| depth_ranked.get(&g.name).copied().unwrap_or(usize::MAX));

        // glyphsLib flattens a glyph that uses smart components twice, in two
        // different orders, and both are observable:
        //
        // * the glyph's own outline comes from to_ufo_paths followed by
        //   to_ufo_components, so its own paths come first and the contours
        //   contributed by its smart components follow, in component order:
        //   <https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577f4/Lib/glyphsLib/builder/glyph.py#L207-L208>
        // * a glyph *referenced* as a smart component is flattened by
        //   decompose_smart_components_in_layer, which walks the layer's
        //   `_shapes` in file order:
        //   <https://github.com/googlefonts/glyphsLib/blob/c4db6b981d577f4/Lib/glyphsLib/builder/smart_components.py#L95-L129>
        //   In a v2 file that is components before paths, because a layer's
        //   keys are written alphabetically; we store the opposite order (see
        //   `RawLayer::build`), so walk it accordingly.
        //
        // Keep both: `self.glyphs` gets the first, `as_referenced` the second,
        // and a smart component reference resolves against `as_referenced`.
        let v2 = self.format_version.is_v2();
        let mut as_referenced: BTreeMap<SmolStr, Glyph> = BTreeMap::new();

        // convert the smart components to normal outlines, per-glyph
        for mut glyph in glyphs_with_smart_components {
            let mut referenced = glyph.clone();
            for (layer, ref_layer) in glyph.layers.iter_mut().zip(referenced.layers.iter_mut()) {
                // Snapshot the glyph's own explicit anchors which represent the designer's
                // intent and must not be overridden by interpolated smart component anchors.
                let explicit_anchor_names: HashSet<SmolStr> =
                    layer.anchors.iter().map(|a| a.name.clone()).collect();
                let old_shapes = std::mem::take(&mut layer.shapes);
                // the glyph's own paths, and everything the components turn
                // into, kept apart so we can assemble both orders
                let mut own_paths = Vec::new();
                let mut from_components = Vec::new();
                let mut in_file_order = Vec::new();
                // where each old shape ends up in each order, if it isn't a
                // smart component, so hints stay on their shapes
                let mut new_indices = vec![None; old_shapes.len()];
                let mut new_ref_indices = vec![None; old_shapes.len()];
                for old_index in shapes_in_file_order(&old_shapes, v2) {
                    let shape = &old_shapes[old_index];
                    if let Some(comp) = shape.as_component()
                        && let Some(ref_glyph) = as_referenced
                            .get(&comp.name)
                            .or_else(|| self.glyphs.get(&comp.name))
                            .filter(|g| !g.smart_component_axes.is_empty())
                    {
                        log::debug!(
                            "instantiating smart component '{}' for '{}'",
                            comp.name,
                            glyph.name
                        );
                        let instance = crate::smart_components::instantiate_for_layer(
                            layer.master_id(),
                            comp,
                            ref_glyph,
                        )
                        .map_err(|issue| Error::BadSmartComponent {
                            glyph: glyph.name.clone(),
                            component: comp.name.clone(),
                            issue,
                        })?;
                        from_components.extend(instance.shapes.iter().cloned());
                        in_file_order.extend(instance.shapes);
                        // Add anchors from smart component, skipping any that
                        // would override the glyph's explicit anchors.
                        let new_anchors: Vec<_> = instance
                            .anchors
                            .into_iter()
                            .filter(|a| !explicit_anchor_names.contains(&a.name))
                            .collect();
                        // When duplicates exist among smart component anchors,
                        // keep the last one (matching Glyphs.app).
                        let new_names: HashSet<&SmolStr> =
                            new_anchors.iter().map(|a| &a.name).collect();
                        layer.anchors.retain(|a| !new_names.contains(&a.name));
                        layer.anchors.extend(new_anchors);
                    } else if shape.as_component().is_some() {
                        new_indices[old_index] = Some(ShapeSlot::Component(from_components.len()));
                        new_ref_indices[old_index] = Some(in_file_order.len());
                        from_components.push(shape.clone());
                        in_file_order.push(shape.clone());
                    } else {
                        new_indices[old_index] = Some(ShapeSlot::OwnPath(own_paths.len()));
                        new_ref_indices[old_index] = Some(in_file_order.len());
                        own_paths.push(shape.clone());
                        in_file_order.push(shape.clone());
                    }
                }
                // components follow the glyph's own paths
                let n_own_paths = own_paths.len();
                let new_indices: Vec<_> = new_indices
                    .into_iter()
                    .map(|slot| {
                        slot.map(|slot| match slot {
                            ShapeSlot::OwnPath(idx) => idx,
                            ShapeSlot::Component(idx) => n_own_paths + idx,
                        })
                    })
                    .collect();
                layer.shapes = own_paths;
                layer.shapes.extend(from_components);
                reindex_hints(&mut layer.hints, &new_indices);
                ref_layer.shapes = in_file_order;
                ref_layer.anchors = layer.anchors.clone();
                reindex_hints(&mut ref_layer.hints, &new_ref_indices);
            }
            as_referenced.insert(glyph.name.clone(), referenced);
            // replace the old glyph with the new, component-free glyph
            self.glyphs.insert(glyph.name.clone(), glyph);
        }
        Ok(())
    }

    // insert corner components into glyphs that have them
    fn insert_all_corner_components(&mut self) -> Result<(), Error> {
        // Find all glyphs that have corner component hints
        let glyphs_with_corners: Vec<_> = self
            .glyphs
            .values()
            .filter(|glyph| {
                glyph
                    .layers
                    .iter()
                    .chain(glyph.bracket_layers.iter())
                    .any(|layer| {
                        layer
                            .hints
                            .iter()
                            .any(|hint| hint.type_ == HintType::Corner)
                    })
            })
            .cloned()
            .collect();

        if glyphs_with_corners.is_empty() {
            return Ok(());
        }

        for mut glyph in glyphs_with_corners {
            for layer in glyph
                .layers
                .iter_mut()
                .chain(glyph.bracket_layers.iter_mut())
            {
                crate::corner_components::insert_corner_components_for_layer(layer, &self.glyphs)
                    .map_err(|issue| Error::BadCornerComponent {
                    glyph: glyph.name.clone(),
                    issue,
                })?;
            }

            self.glyphs.insert(glyph.name.clone(), glyph);
        }

        Ok(())
    }

    // load without propagating anchors or components
    pub(crate) fn load_raw(glyphs_file: impl AsRef<path::Path>) -> Result<Font, Error> {
        RawFont::load(glyphs_file.as_ref()).and_then(Font::try_from)
    }

    pub fn default_master(&self) -> &FontMaster {
        &self.masters[self.default_master_idx]
    }

    /// Whether the source is a Glyphs 2 file, one without a `.formatVersion`.
    pub fn is_glyphs2(&self) -> bool {
        self.format_version.is_v2()
    }

    /// Apply the alternate (bracket) layers for a static font built at
    /// `location`, in design coordinates in the order of the axes.
    ///
    /// At a single location each alternate layer either applies or doesn't, so
    /// there is nothing to switch at runtime. As in Glyphs 3.5 static exports,
    /// an alternate layer whose axis rules all contain the location (both ends
    /// inclusive) replaces its master's layer, the last one in the file winning
    /// if several do; then all alternate layers are dropped.
    pub fn apply_alternate_layers(&mut self, location: &[OrderedFloat<f64>]) {
        for glyph in self.glyphs.values_mut() {
            for bracket in std::mem::take(&mut glyph.bracket_layers) {
                let applies =
                    bracket
                        .attributes
                        .axis_rules
                        .iter()
                        .zip(location)
                        .all(|(rule, pos)| {
                            rule.min.is_none_or(|min| min <= *pos)
                                && rule.max.is_none_or(|max| *pos <= max)
                        });
                if !applies {
                    continue;
                }
                let Some(layer) = glyph
                    .layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == bracket.master_id())
                else {
                    continue;
                };
                *layer = Layer {
                    layer_id: std::mem::take(&mut layer.layer_id),
                    associated_master_id: None,
                    attributes: std::mem::take(&mut layer.attributes),
                    smart_component_positions: std::mem::take(&mut layer.smart_component_positions),
                    ..bracket
                };
            }
        }
    }

    /// Apply the parameters of the instance at `index` that edit glyphs, for a
    /// static font built for that instance.
    ///
    /// For now those are 'Replace Prefix', 'Replace Feature', 'Rename
    /// Glyphs', then 'Reencode Glyphs'. Components are then aligned again,
    /// as Glyphs aligns them when it exports.
    pub fn apply_instance_parameters(&mut self, index: usize) {
        let params = &self.instances[index].custom_parameters;
        let prefix_replacements = params.replace_prefix.clone();
        let feature_replacements = params.replace_feature.clone();
        let removed_features = params.remove_features.clone();
        let renames = params.rename_glyphs.clone().unwrap_or_default();
        let reencodings = params.reencode_glyphs.clone().unwrap_or_default();
        let removed_glyphs = params.remove_glyphs.clone();
        let decomposed_glyphs = params.decompose_glyphs.clone();
        self.replace_prefixes(&prefix_replacements);
        self.replace_features(&feature_replacements);
        self.remove_features(&removed_features);
        let renames = self.expand_glyph_renames(&renames);
        self.keep_decomposed_drawings(&decomposed_glyphs, &renames);
        self.rename_glyphs(&renames);
        self.reencode_glyphs(reencodings);
        self.realign_components();
        // last, so that a name a rename swapped a drawing into is what goes
        self.remove_glyphs(&removed_glyphs);
        self.update_automatic_features();
    }

    /// Bring the automatic classes and features in line with the glyphs that
    /// export, as Glyphs generates them again for an instance; code written
    /// by hand stays as it is. See [`crate::automatic_features`].
    fn update_automatic_features(&mut self) {
        let exports: HashSet<SmolStr> = self
            .glyphs
            .values()
            .filter(|glyph| glyph.export)
            .map(|glyph| glyph.name.clone())
            .collect();
        let is_aalt =
            |kind: &FeatureKind| matches!(kind, FeatureKind::Feature(tag) if tag == "aalt");
        let mut emptied = Vec::new();
        for (index, snippet) in self.features.iter_mut().enumerate() {
            if !snippet.automatic || is_aalt(&snippet.kind) {
                continue;
            }
            match &snippet.kind {
                FeatureKind::Class => {
                    snippet.content = automatic_features::filter_class(&snippet.content, &exports);
                }
                FeatureKind::Feature(tag) => {
                    let (content, rules) =
                        automatic_features::filter_feature(&snippet.content, &exports);
                    if rules == 0 {
                        debug!("automatic feature '{tag}' has no rule left for this instance");
                        emptied.push(index);
                    }
                    snippet.content = content;
                }
                FeatureKind::Prefix(_) => (),
            }
        }
        for index in emptied.into_iter().rev() {
            self.features.remove(index);
        }
        let present: HashSet<SmolStr> = self
            .features
            .iter()
            .filter(|snippet| !snippet.disabled)
            .filter_map(|snippet| match &snippet.kind {
                FeatureKind::Feature(tag) => Some(tag.clone()),
                _ => None,
            })
            .collect();
        self.features.retain_mut(|snippet| {
            if !snippet.automatic || !is_aalt(&snippet.kind) {
                return true;
            }
            let (content, left) =
                automatic_features::filter_aalt(&snippet.content, &exports, &present);
            snippet.content = content;
            left > 0
        });
    }

    /// Apply 'Remove Features': the features with these tags are not
    /// compiled.
    ///
    /// Only the feature code the source holds; the features fontc writes
    /// itself (`kern`, `mark`, `mkmk`) are not affected. A tag the font has
    /// no feature for is ignored, as in Glyphs.
    fn remove_features(&mut self, tags: &[SmolStr]) {
        self.features.retain(
            |feature| !matches!(&feature.kind, FeatureKind::Feature(tag) if tags.contains(tag)),
        );
    }

    /// The 'Rename Glyphs' entries with their wildcards expanded against the
    /// font's glyphs, in order.
    ///
    /// `*.ss01=*` stands for `a.ss01=a`, `b.ss01=b`, … for every glyph whose
    /// name the left side matches, the `*` on the right taking what it
    /// matched. An entry with more than one `*` on a side, or one on only one
    /// side, is ignored with a warning.
    fn expand_glyph_renames(&self, renames: &[(SmolStr, SmolStr)]) -> Vec<(SmolStr, SmolStr)> {
        let mut expanded = Vec::new();
        for (a, b) in renames {
            let wildcards = (a.matches('*').count(), b.matches('*').count());
            match wildcards {
                (0, 0) => expanded.push((a.clone(), b.clone())),
                (1, 1) => {
                    let (prefix, suffix) = a.split_once('*').unwrap();
                    for name in self.glyphs.keys() {
                        if let Some(stem) = wildcard_stem(name, prefix, suffix) {
                            expanded.push((name.clone(), b.replacen('*', stem, 1).into()));
                        }
                    }
                }
                _ => warn!(
                    "'Rename Glyphs' entry '{a}={b}' needs one '*' on each side or none; skipped"
                ),
            }
        }
        expanded
    }

    /// Apply 'Remove Glyphs': the glyphs it names, or whose names match one
    /// of its `*` patterns, don't export.
    ///
    /// Glyphs leaves them out of the instance. Not exporting is fontc's way of
    /// saying the same thing: they are not in the font, and a component that
    /// uses one is decomposed into the glyph that has it.
    fn remove_glyphs(&mut self, patterns: &[SmolStr]) {
        for pattern in patterns {
            let mut matched = false;
            for glyph in self.glyphs.values_mut() {
                if wildcard_match(pattern, &glyph.name) {
                    glyph.export = false;
                    matched = true;
                }
            }
            if !matched {
                debug!("'Remove Glyphs' entry '{pattern}' matches no glyph");
            }
        }
    }

    /// Apply the default master's 'Replace Prefix' and 'Replace Feature' to the
    /// font's features.
    ///
    /// glyphsLib applies a master's replacements to the feature text of that
    /// master's UFO. Exactly one feature file reaches a font we build, the one
    /// ufo2ft compiles: the default source's. So the default master's
    /// replacements are the ones to honor; where another master's differ we
    /// say so, as fontmake would compile each master's features and merge the
    /// layout tables.
    ///
    /// <https://github.com/googlefonts/glyphsLib/blob/682ff4b177/Lib/glyphsLib/builder/custom_params.py#L966-L1012>
    fn apply_default_master_feature_replacements(&mut self) {
        // a font with no masters at all appears in tests; it has no default
        let Some(default_master) = self.masters.get(self.default_master_idx) else {
            return;
        };
        let replacements = |master: &FontMaster| {
            (
                master.custom_parameters.replace_prefix.clone(),
                master.custom_parameters.replace_feature.clone(),
            )
        };
        let (prefixes, features) = replacements(default_master);
        let differing = self.masters_with_differing_feature_replacements();
        if !differing.is_empty() {
            warn!(
                "Compiling only the default master's features ({}); the Replace Prefix/Replace Feature of {} differ and are ignored",
                default_master.name,
                differing.join(", ")
            );
        }
        self.replace_prefixes(&prefixes);
        self.replace_features(&features);
    }

    /// The names of the masters whose 'Replace Prefix'/'Replace Feature' differ
    /// from the default master's, in source order.
    fn masters_with_differing_feature_replacements(&self) -> Vec<&str> {
        let replacements = |master: &FontMaster| {
            (
                master.custom_parameters.replace_prefix.clone(),
                master.custom_parameters.replace_feature.clone(),
            )
        };
        let Some(default_master) = self.masters.get(self.default_master_idx) else {
            return Vec::new();
        };
        self.masters
            .iter()
            .filter(|master| replacements(master) != replacements(default_master))
            .map(|master| master.name.as_str())
            .collect()
    }

    /// Apply 'Replace Prefix': each entry replaces the code of the prefixes
    /// with its name.
    ///
    /// A name the font has no prefix for is ignored, as in Glyphs.
    fn replace_prefixes(&mut self, replacements: &[(SmolStr, String)]) {
        for (name, code) in replacements {
            let mut prefixes = self
                .features
                .iter_mut()
                .filter(|f| matches!(&f.kind, FeatureKind::Prefix(n) if n == name))
                .peekable();
            if prefixes.peek().is_none() {
                warn!("'Replace Prefix' names '{name}', which isn't in the font; ignored");
            }
            for prefix in prefixes {
                prefix.content = format!("# Prefix: {name}\n{code}");
                // the instance's own code, which Glyphs leaves as it is
                prefix.automatic = false;
            }
        }
    }

    /// Apply 'Replace Feature': each entry replaces the code of the first
    /// feature with its tag.
    ///
    /// A tag the font has no feature for is ignored, as in Glyphs. As in
    /// [glyphsLib], the new code replaces the whole body, `# automatic` line
    /// and feature names included.
    ///
    /// [glyphsLib]: https://github.com/googlefonts/glyphsLib/blob/9a344416/Lib/glyphsLib/builder/features.py#L305-L315
    fn replace_features(&mut self, replacements: &[(SmolStr, String)]) {
        for (tag, code) in replacements {
            let Some(feature) = self
                .features
                .iter_mut()
                .find(|f| matches!(&f.kind, FeatureKind::Feature(t) if t == tag))
            else {
                warn!("'Replace Feature' names '{tag}', which isn't in the font; ignored");
                continue;
            };
            let newline = if code.ends_with('\n') { "" } else { "\n" };
            feature.content = format!("feature {tag} {{\n{code}{newline}}} {tag};");
            // the instance's own code, which Glyphs leaves as it is
            feature.automatic = false;
        }
    }

    /// Apply 'Rename Glyphs': each entry `a=b` swaps the drawings of `a`
    /// and `b`.
    ///
    /// The layers (outlines, components, widths and anchors) move, and so do
    /// the categories, kerning groups and kerning exceptions; see
    /// [`Glyph::swap_data`] for what stays with the name.
    ///
    /// When the font has `a` but no `b`, `a` is renamed `b`, as Glyphs does
    /// (`*.cv02=*.ss03` makes `a.ss03` from `a.cv02`): the glyph
    /// keeps its drawing, codepoints and categories, components and kerning
    /// that named it name it anew, and it exports under its new name, with
    /// no production name, as in Glyphs' exports.
    ///
    /// A glyph the renames give a new name, swapped or moved, keeps the
    /// drawings of its components: they are renamed along with the glyphs
    /// they use. With `a.sc=a`, where `a.sc` is `a` moved down, `a` becomes
    /// `a.sc` moved down, not a composite of itself; with
    /// `*.cv01.ss02=*.ss02` and `*.cv01=*`, `b.cv01.ss02` made of `a.cv01`
    /// becomes `b.ss02` made of `a`, the `a.cv01` drawing. Every other glyph
    /// keeps its components by name, and so shows the drawing now under
    /// that name. Both are what Glyphs 3.5 and 4.1 export.
    fn rename_glyphs(&mut self, renames: &[(SmolStr, SmolStr)]) {
        // for each swapped glyph, the name its drawing had before
        let mut origin: HashMap<SmolStr, SmolStr> = HashMap::new();
        for (a, b) in renames {
            if self.glyphs.contains_key(a) && !self.glyphs.contains_key(b) {
                self.move_glyph(a, b);
                let from = origin.remove(a).unwrap_or_else(|| a.clone());
                origin.insert(b.clone(), from);
                continue;
            }
            if let Some(missing) = [a, b].into_iter().find(|n| !self.glyphs.contains_key(*n)) {
                warn!(
                    "'Rename Glyphs' names '{missing}', which isn't in the font; '{a}={b}' skipped"
                );
                continue;
            }
            if a == b {
                continue;
            }
            let mut glyph = self.glyphs.remove(a).unwrap();
            glyph.swap_data(self.glyphs.get_mut(b).unwrap());
            self.glyphs.insert(a.clone(), glyph);
            let from_a = origin.get(a).unwrap_or(a).clone();
            let from_b = origin.get(b).unwrap_or(b).clone();
            origin.insert(a.clone(), from_b);
            origin.insert(b.clone(), from_a);
        }
        let new_names: HashMap<_, _> = origin
            .into_iter()
            .filter(|(name, from)| name != from)
            .map(|(name, from)| (from, name))
            .collect();
        for name in new_names.values() {
            let glyph = self.glyphs.get_mut(name).unwrap();
            for shape in glyph
                .layers
                .iter_mut()
                .chain(glyph.bracket_layers.iter_mut())
                .flat_map(|layer| layer.shapes.iter_mut())
            {
                if let Shape::Component(component) = shape
                    && let Some(new_name) = new_names.get(&component.name)
                {
                    component.name = new_name.clone();
                }
            }
        }
        self.kerning_ltr.rename_glyphs(&new_names);
        self.kerning_rtl.rename_glyphs(&new_names);
    }

    /// Keep the drawings the glyphs 'Decompose Glyphs' lists have in the
    /// source, whatever 'Rename Glyphs' then does with the names their
    /// components use.
    ///
    /// Glyphs decomposes them before it renames: with `*.cv01=*` and
    /// `dollar` made of `S.cv01` in 'Decompose Glyphs', `dollar` keeps the
    /// `S.cv01` drawing, now `S`, where by name it would show the other one.
    ///
    /// Each component of such a glyph whose drawing a rename reaches is
    /// pointed at a copy of the glyph it uses, a copy that doesn't export and
    /// so is decomposed, as every component of a glyph that doesn't export
    /// is. The copy is made of copies too, so nothing a rename does reaches
    /// the drawing.
    fn keep_decomposed_drawings(&mut self, decomposed: &[SmolStr], renames: &[(SmolStr, SmolStr)]) {
        const SUFFIX: &str = ".before-rename";
        let renamed: HashSet<&SmolStr> = renames.iter().flat_map(|(a, b)| [a, b]).collect();
        if renamed.is_empty() {
            return;
        }
        let components = |glyph: &Glyph| -> Vec<SmolStr> {
            glyph
                .layers
                .iter()
                .chain(glyph.bracket_layers.iter())
                .flat_map(Layer::components)
                .map(|component| component.name.clone())
                .collect()
        };
        // what a listed glyph is made of, through every level
        let made_of = |name: &SmolStr| -> BTreeSet<SmolStr> {
            let mut parts = BTreeSet::new();
            let mut pending = vec![name.clone()];
            while let Some(name) = pending.pop() {
                let Some(glyph) = self.glyphs.get(&name) else {
                    continue;
                };
                for part in components(glyph) {
                    if self.glyphs.contains_key(&part) && parts.insert(part.clone()) {
                        pending.push(part);
                    }
                }
            }
            parts
        };
        let mut listed = Vec::new();
        let mut kept = BTreeSet::new();
        for name in decomposed {
            let parts = made_of(name);
            if parts.iter().any(|part| renamed.contains(part)) {
                listed.push(name.clone());
                kept.extend(parts);
            }
        }
        let copy_name = |name: &SmolStr| SmolStr::from(format!("{name}{SUFFIX}"));
        let point_at_copies = |glyph: &mut Glyph| {
            for shape in glyph
                .layers
                .iter_mut()
                .chain(glyph.bracket_layers.iter_mut())
                .flat_map(|layer| layer.shapes.iter_mut())
            {
                if let Shape::Component(component) = shape
                    && kept.contains(&component.name)
                {
                    component.name = copy_name(&component.name);
                }
            }
        };
        for name in &listed {
            point_at_copies(self.glyphs.get_mut(name).unwrap());
        }
        for name in &kept {
            let mut copy = self.glyphs[name].clone();
            point_at_copies(&mut copy);
            copy.name = copy_name(name);
            copy.export = false;
            copy.unicode.clear();
            copy.production_name = None;
            self.glyph_order.push(copy.name.clone());
            self.glyphs.insert(copy.name.clone(), copy);
        }
    }

    /// Align components again, as Glyphs does when it exports an instance.
    ///
    /// A source holds the positions Glyphs' automatic alignment gave its
    /// components, and the widths it gave the glyphs they make. A rename that
    /// puts another drawing, of another size, under a component's name
    /// leaves them stale. A component whose `alignment` is `-1` stays where
    /// it is; for the others, as Glyphs 3.5 and 4.1 export them:
    ///
    /// * A component after the first attaches by anchors. One of its `_x`
    ///   anchors goes on the `x` anchor of a component before it, or, where
    ///   the component names an anchor (`top_2`, `#join_top`), its `_top`
    ///   (`_#join`) goes on that one. One with no anchor to attach to
    ///   stays where it is. So do all the components of a layer that also
    ///   has paths, smart components included (they are paths by now):
    ///   Glyphs 3.5 leaves those where the source puts them.
    /// * A component that is its glyph's only shape goes to the left edge,
    ///   and the glyph takes its width, scaled, where it is a letter, or
    ///   where the glyph is its `.case` variant: `bar.case` holding `bar`,
    ///   or holding another `.case` glyph, turned or flipped. Other lone
    ///   components, such as `bar.alt`'s, `bar.case.ss01`'s, or a mark's
    ///   in a spacing accent, keep the position and width the source gives
    ///   them.
    ///
    /// Glyphs' exports of the synthetic `glyphs3/FG396Oracle.glyphs` show
    /// each case. Where Glyphs saved its own alignment, this gives the same
    /// positions back; it changes only what a rename (or an edit outside
    /// Glyphs) left stale. The glyphs a glyph uses are aligned first, so a
    /// width a lone component takes is already the aligned one.
    fn realign_components(&mut self) {
        let names: Vec<SmolStr> = self.glyphs.keys().cloned().collect();
        let mut done = HashSet::new();
        for name in &names {
            self.realign_glyph(name, &mut done);
        }
    }

    fn realign_glyph(&mut self, name: &SmolStr, done: &mut HashSet<SmolStr>) {
        if !done.insert(name.clone()) {
            return;
        }
        let Some(glyph) = self.glyphs.get(name) else {
            return;
        };
        let parts: Vec<SmolStr> = glyph
            .layers
            .iter()
            .flat_map(Layer::components)
            .map(|component| component.name.clone())
            .collect();
        for part in &parts {
            self.realign_glyph(part, done);
        }
        let realigned: Vec<(usize, Layer)> = self.glyphs[name]
            .layers
            .iter()
            .enumerate()
            .filter_map(|(index, layer)| Some((index, self.realigned_layer(name, layer)?)))
            .collect();
        let glyph = self.glyphs.get_mut(name).unwrap();
        for (index, layer) in realigned {
            glyph.layers[index] = layer;
        }
    }

    /// `layer` of the glyph `name` with its components aligned, if that
    /// moves anything; see [`Self::realign_components`].
    fn realigned_layer(&self, name: &str, layer: &Layer) -> Option<Layer> {
        const EPSILON: f64 = 1e-9;
        let layer_of = |glyph: &str| {
            self.glyphs
                .get(glyph)?
                .layers
                .iter()
                .find(|other| other.layer_id == layer.layer_id)
        };
        let aligned = |component: &Component| component.alignment != Some(-1);
        if let [Shape::Component(component)] = layer.shapes.as_slice() {
            let base = layer_of(&component.name)?;
            let category = self.glyphs[&component.name].category;
            let [a, b, c, _, e, f] = component.transform.as_coeffs();
            if !aligned(component)
                || !lone_component_aligns(name, &component.name, category)
                || b.abs() > EPSILON
                || c.abs() > EPSILON
            {
                return None;
            }
            let width = base.width.0 * a.abs();
            let x = if a < 0.0 { width } else { 0.0 };
            if (e - x).abs() < EPSILON && (layer.width.0 - width).abs() < EPSILON {
                return None;
            }
            let mut layer = layer.clone();
            layer.width = width.into();
            if let Shape::Component(component) = &mut layer.shapes[0] {
                component.transform = component.transform.with_translation((x, f).into());
            }
            return Some(layer);
        }
        if layer
            .shapes
            .iter()
            .any(|shape| matches!(shape, Shape::Path(_)))
        {
            return None;
        }
        let mut placed: HashMap<SmolStr, Point> = HashMap::new();
        let mut moved: Vec<(usize, Affine)> = Vec::new();
        for (index, shape) in layer.shapes.iter().enumerate() {
            let Shape::Component(component) = shape else {
                continue;
            };
            let Some(base) = layer_of(&component.name) else {
                continue;
            };
            let mut transform = component.transform;
            if index > 0
                && aligned(component)
                && let Some((target, own)) = attachment(component, base, &placed)
            {
                let [a, b, c, d, e, f] = transform.as_coeffs();
                let at = target - Affine::new([a, b, c, d, 0.0, 0.0]) * own;
                if (at.x - e).abs() > EPSILON || (at.y - f).abs() > EPSILON {
                    transform = transform.with_translation(at);
                    moved.push((index, transform));
                }
            }
            for anchor in base.anchors.iter().filter(|a| !a.name.starts_with('_')) {
                placed.insert(anchor.name.clone(), transform * anchor.pos);
            }
        }
        if moved.is_empty() {
            return None;
        }
        let mut layer = layer.clone();
        for (index, transform) in moved {
            if let Shape::Component(component) = &mut layer.shapes[index] {
                component.transform = transform;
            }
        }
        Some(layer)
    }

    /// Give the glyph `from` the name `to`, which no glyph has, in its place
    /// in the glyph order and in every component and kerning pair that names
    /// it.
    fn move_glyph(&mut self, from: &SmolStr, to: &SmolStr) {
        let mut glyph = self.glyphs.remove(from).unwrap();
        glyph.name = to.clone();
        // Glyphs' own exports: a glyph renamed this way goes by its new name,
        // not a production name looked up for the old one, and exports
        // whatever the old one did, export status being the name's (as it
        // is in a swap; with `*.cv02=*.ss03`, an `export = 0` `a.cv02`
        // exports as `a.ss03`)
        glyph.production_name = None;
        glyph.export = true;
        self.glyphs.insert(to.clone(), glyph);
        for name in self.glyph_order.iter_mut().filter(|name| *name == from) {
            *name = to.clone();
        }
        for shape in self
            .glyphs
            .values_mut()
            .flat_map(|glyph| {
                glyph
                    .layers
                    .iter_mut()
                    .chain(glyph.bracket_layers.iter_mut())
            })
            .flat_map(|layer| layer.shapes.iter_mut())
        {
            if let Shape::Component(component) = shape
                && component.name == *from
            {
                component.name = to.clone();
            }
        }
        for class in self
            .features
            .iter_mut()
            .filter(|snippet| snippet.automatic && snippet.kind == FeatureKind::Class)
        {
            class.content = automatic_features::rename_in_class(&class.content, from, to);
        }
        let renamed = HashMap::from([(from.clone(), to.clone())]);
        self.kerning_ltr.rename_glyphs(&renamed);
        self.kerning_rtl.rename_glyphs(&renamed);
    }

    /// Apply 'Reencode Glyphs', as Glyphs documents it: each entry replaces
    /// the codepoints of a glyph the font has, taking them from any other
    /// glyph that has them, and an entry that lists none clears them. As in
    /// Glyphs 3.5 and 4.1.1, the first entry for a glyph wins.
    fn reencode_glyphs(&mut self, reencodings: Vec<Reencoding>) {
        let mut seen = HashSet::new();
        for Reencoding { glyph, codepoints } in reencodings {
            if !self.glyphs.contains_key(&glyph) {
                warn!("'Reencode Glyphs' names '{glyph}', which isn't in the font");
                continue;
            }
            if !seen.insert(glyph.clone()) {
                continue;
            }
            for other in self.glyphs.values_mut() {
                other.unicode.retain(|cp| !codepoints.contains(cp));
            }
            self.glyphs.get_mut(&glyph).unwrap().unicode = codepoints;
        }
    }

    /// Reduce the font to the master with the given id, as if it were the only
    /// one, e.g. to build a static instance at that master's location from a
    /// source whose masters are not compatible.
    ///
    /// The other masters go, with everything keyed by their ids: their layers,
    /// alternate (bracket) layers and kerning. So do the virtual masters and
    /// all intermediate (brace) layers, the kept master's too: they are
    /// elsewhere in the variation space. The kept master's own layers,
    /// alternate layers and kerning remain. If it links its metrics to another
    /// master ("Link Metrics With Master"), the kerning of that master remains
    /// too, and the widths of its layers are copied onto the kept master's.
    /// Axes, axis mappings and instances are unchanged, so instances keep their
    /// locations and classes.
    ///
    /// The kept master becomes the default master, so whatever is taken from
    /// the default master (e.g. glyph categories inferred from its anchors) now
    /// comes from it.
    ///
    /// Returns false, leaving the font unchanged, if no master has that id.
    pub fn retain_master(&mut self, master_id: &str) -> bool {
        let Some(index) = self.masters.iter().position(|m| m.id == master_id) else {
            return false;
        };
        let master = self.masters.swap_remove(index);
        let metrics_source_id = master.metrics_source_id.clone();
        self.masters = vec![master];
        self.default_master_idx = 0;
        self.virtual_masters.clear();
        for glyph in self.glyphs.values_mut() {
            // Resolve the linked widths before the layers they come from go,
            // like glyphsLib's effective_width: master layers only.
            if let Some(source_id) = metrics_source_id.as_deref()
                && let Some(linked) = glyph.layers.iter().find(|l| l.layer_id == source_id)
            {
                let (width, vert_width, vert_origin) =
                    (linked.width, linked.vert_width, linked.vert_origin);
                for layer in glyph.layers.iter_mut() {
                    if layer.layer_id == master_id {
                        layer.width = width;
                        layer.vert_width = vert_width.or(layer.vert_width);
                        layer.vert_origin = vert_origin.or(layer.vert_origin);
                    }
                }
            }
            glyph
                .layers
                .retain(|layer| layer.master_id() == master_id && !layer.is_intermediate());
            glyph
                .bracket_layers
                .retain(|layer| layer.master_id() == master_id);
        }
        let keep_kerning = |id: &str| id == master_id || metrics_source_id.as_deref() == Some(id);
        self.kerning_ltr.retain_masters(keep_kerning);
        self.kerning_rtl.retain_masters(keep_kerning);
        true
    }

    /// Whether any glyph in the font uses `glyph_name` as a component.
    pub fn is_used_as_component(&self, glyph_name: &str) -> bool {
        self.glyphs.values().any(|g| {
            g.layers
                .iter()
                .chain(g.bracket_layers.iter())
                .flat_map(|l| l.shapes.iter())
                .any(|shape| matches!(shape, Shape::Component(c) if c.name == glyph_name))
        })
    }

    /// The id of the master that supplies the given master's kerning.
    ///
    /// "Link Metrics With Master"/"Link Metrics With First Master" replaces a
    /// master's own kerning with the linked master's.
    ///
    /// <https://github.com/googlefonts/glyphsLib/blob/682ff4b17711/Lib/glyphsLib/builder/kerning.py#L33-L35>
    pub fn kerning_source_id<'a>(&'a self, master_id: &'a str) -> &'a str {
        self.masters
            .iter()
            .find(|m| m.id == master_id)
            .and_then(|m| m.metrics_source_id.as_deref())
            .unwrap_or(master_id)
    }

    /// Whether the given master declares any kerning, LTR or RTL.
    pub fn has_kerns_for_master(&self, master_id: &str) -> bool {
        self.kerning_ltr
            .get(master_id)
            .is_some_and(|k| !k.is_empty())
            || self
                .kerning_rtl
                .get(master_id)
                .is_some_and(|k| !k.is_empty())
    }

    /// <https://handbook.glyphsapp.com/exports/>
    pub fn variable_export_settings(&self, master: &FontMaster) -> Option<&Instance> {
        variable_instance_for(&self.instances, &master.name)
    }

    /// Get the default (English) value for a name property.
    ///
    /// Searches for a value with language "dflt", "default", or "ENG" in the all_names field,
    /// in order of preference: dflt > default > ENG > first value.
    /// Returns None if the property key doesn't exist or has no values.
    pub fn get_default_name(&self, key: &str) -> Option<&str> {
        let values = self.all_names.get(key)?;
        let scale = values.len() as i32;
        values
            .iter()
            .enumerate()
            .map(|(i, (lang, val))| {
                (
                    default_language_score(lang.as_str(), i, scale),
                    val.as_str(),
                )
            })
            .min()
            .map(|(_, val)| val)
    }

    /// Get all localized values for a name property.
    ///
    /// Returns an iterator of (language code, value) tuples. Default languages
    /// ("dflt", "default", "ENG") are excluded.
    pub fn get_localized_names(&self, key: &str) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.all_names
            .get(key)
            .into_iter()
            .flat_map(|v| v.iter())
            .filter(|(lang, _)| !matches!(lang.as_str(), "dflt" | "default" | "ENG"))
            .map(|(lang, val)| (lang.as_str(), val.as_str()))
    }

    /// Iterate over all default name entries.
    ///
    /// Returns an iterator of (property key, default value) tuples.
    /// Uses priority order: dflt > default > ENG > first value.
    pub fn default_names(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.all_names
            .keys()
            .filter_map(|key| self.get_default_name(key).map(|val| (key.as_str(), val)))
    }

    /// Iterate over all localized name entries.
    ///
    /// Returns an iterator of (property key, language code, value) tuples.
    /// Default languages ("dflt", "default", "ENG") are excluded.
    pub fn localized_names(&self) -> impl Iterator<Item = (&str, &str, &str)> + '_ {
        self.all_names.iter().flat_map(|(key, values)| {
            values
                .iter()
                .filter(|(lang, _)| !matches!(lang.as_str(), "dflt" | "default" | "ENG"))
                .map(move |(lang, val)| (key.as_str(), lang.as_str(), val.as_str()))
        })
    }

    pub fn vendor_id(&self) -> Option<&str> {
        self.get_default_name("vendorID")
    }
}

//https://github.com/googlefonts/glyphsLib/blob/c4db6b981d/Lib/glyphsLib/builder/bracket_layers.py#L258
fn synthesize_bracket_layer(
    old_layer: &Layer,
    box_: BTreeMap<String, AxisRule>,
    axes: &[Axis],
) -> Layer {
    let mut new_layer = old_layer.clone();
    new_layer.associated_master_id = Some(std::mem::take(&mut new_layer.layer_id));
    new_layer.attributes.axis_rules = axes
        .iter()
        .map(|axis| box_.get(&axis.tag).cloned().unwrap_or_default())
        .collect();

    new_layer
}

/// Convert [kurbo::Point] to this for eq and hash/
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PointForEqAndHash {
    x: OrderedFloat<f64>,
    y: OrderedFloat<f64>,
}

impl PointForEqAndHash {
    fn new(point: Point) -> PointForEqAndHash {
        point.into()
    }
}

impl From<Point> for PointForEqAndHash {
    fn from(value: Point) -> Self {
        PointForEqAndHash {
            x: value.x.into(),
            y: value.y.into(),
        }
    }
}

/// Convert [kurbo::Affine] to this for eq and hash/
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AffineForEqAndHash([OrderedFloat<f64>; 6]);

impl From<Affine> for AffineForEqAndHash {
    fn from(value: Affine) -> Self {
        Self(value.as_coeffs().map(|coeff| coeff.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Font, FontMaster, Node, Shape, plist::FromPlist, smart_components};
    use std::{
        collections::{BTreeMap, BTreeSet, HashSet},
        path::{Path, PathBuf},
    };

    use ordered_float::OrderedFloat;

    use pretty_assertions::assert_eq;

    use kurbo::{Affine, Point, Rect, Vec2};

    use rstest::rstest;
    use smol_str::ToSmolStr;

    fn testdata_dir() -> PathBuf {
        // working dir varies CLI vs VSCode
        let mut dir = Path::new("../resources/testdata");
        if !dir.is_dir() {
            dir = Path::new("./resources/testdata");
        }
        assert!(dir.is_dir());
        dir.to_path_buf()
    }

    fn glyphs2_dir() -> PathBuf {
        testdata_dir().join("glyphs2")
    }

    fn glyphs3_dir() -> PathBuf {
        testdata_dir().join("glyphs3")
    }

    // Every glyph's `GSGlyph.category`, `.subCategory` and `.case` as Glyphs
    // 4.1.1 reports them, read inside the app, for the FG-390 oracle source.
    // Its feature predicates select exactly the glyphs these values match.
    // Glyphs 3.5 differs on five, noted.
    #[test]
    fn glyphs_app_values_match_glyphs_4() {
        let font = Font::load(&glyphs3_dir().join("GlyphsAppInfoOracle.glyphs")).unwrap();
        for (name, category, subcategory, case) in [
            (".notdef", Category::Separator, None, Case::NoCase),
            (
                "space",
                Category::Separator,
                Some(Subcategory::Space),
                Case::NoCase,
            ),
            ("period", Category::Punctuation, None, Case::NoCase),
            ("period.t01", Category::Punctuation, None, Case::NoCase),
            ("exclam", Category::Punctuation, None, Case::Upper),
            ("question", Category::Punctuation, None, Case::Upper),
            ("question.ss12", Category::Punctuation, None, Case::Upper),
            ("G", Category::Letter, None, Case::Upper),
            ("G.ss07", Category::Letter, None, Case::Upper),
            ("G.circled", Category::Symbol, None, Case::Upper),
            ("G.circled.ss07", Category::Symbol, None, Case::Upper), // 3.5: Symbol/-/0
            ("A.circled", Category::Symbol, None, Case::NoCase),
            ("A.circled.ss07", Category::Symbol, None, Case::NoCase),
            (
                "eight",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::NoCase,
            ),
            (
                "eight.dnom",
                Category::Number,
                Some(Subcategory::Fraction),
                Case::Minor,
            ),
            (
                "eight.dnom.ss11",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::NoCase,
            ), // 3.5: Number/Fraction/4
            (
                "eight.numr.ss11",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::NoCase,
            ), // 3.5: Number/Fraction/4
            (
                "zero",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::NoCase,
            ),
            (
                "zero.dnom",
                Category::Number,
                Some(Subcategory::Fraction),
                Case::Minor,
            ),
            (
                "zero.dnom.zero",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::NoCase,
            ), // 3.5: Number/Fraction/4
            ("Aogonek", Category::Letter, None, Case::Upper),
            ("Aogonek.loclNAV", Category::Letter, None, Case::Upper),
            ("aogonek", Category::Letter, None, Case::Lower),
            ("aogonek.loclNAV", Category::Letter, None, Case::Lower),
            (
                "florin",
                Category::Symbol,
                Some(Subcategory::Currency),
                Case::NoCase,
            ),
            (
                "florin.osf",
                Category::Symbol,
                Some(Subcategory::Currency),
                Case::Lower,
            ),
            ("a", Category::Letter, None, Case::Lower),
            ("a.sups", Category::Letter, None, Case::Minor),
            ("a.subs", Category::Letter, None, Case::Minor),
            ("a.sinf", Category::Letter, None, Case::Minor),
            (
                "a.numr",
                Category::Letter,
                Some(Subcategory::Fraction),
                Case::Lower,
            ),
            (
                "a.dnom",
                Category::Letter,
                Some(Subcategory::Fraction),
                Case::Lower,
            ),
            (
                "one",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::NoCase,
            ),
            (
                "one.tosf",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::Lower,
            ),
            (
                "one.tf",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::Upper,
            ),
            (
                "one.lf",
                Category::Number,
                Some(Subcategory::DecimalDigit),
                Case::Upper,
            ),
            ("A", Category::Letter, None, Case::Upper),
            ("A.sc", Category::Letter, None, Case::SmallCaps),
            ("A.c2sc", Category::Letter, None, Case::SmallCaps),
            ("a.smcp", Category::Letter, None, Case::SmallCaps),
            ("A.case", Category::Letter, None, Case::Upper),
            ("idotless_dotbelowcomb", Category::Letter, None, Case::Lower),
            ("h_commaabovecomb", Category::Letter, None, Case::Lower),
            (
                "T_h",
                Category::Letter,
                Some(Subcategory::Ligature),
                Case::Upper,
            ),
            ("u1DF01", Category::Letter, None, Case::Lower), // 3.5: Other/-/0
            ("uni1D77", Category::Letter, None, Case::Lower),
            ("b", Category::Symbol, None, Case::Lower),
            ("c", Category::Letter, None, Case::Upper),
        ] {
            assert_eq!(
                font.glyphs[name].glyphs_app_values(),
                GlyphsAppInfo {
                    category,
                    subcategory,
                    case
                },
                "{name}"
            );
        }
    }

    fn round(transform: Affine, digits: u8) -> Affine {
        let m = 10f64.powi(digits as i32);
        let mut coeffs = transform.as_coeffs();
        for c in coeffs.iter_mut() {
            *c = (*c * m).round() / m;
        }
        Affine::new(coeffs)
    }

    #[test]
    fn v2_format_version() {
        let v2_font = glyphs2_dir().join("Mono.glyphs");
        let as_str = std::fs::read_to_string(&v2_font).unwrap();
        assert!(!as_str.contains(".formatVersion"), "only exists in v3");
        let font = RawFont::load(&v2_font).unwrap();
        // falls back to default
        assert_eq!(font.format_version, FormatVersion::V2);
    }

    #[test]
    fn skips_layers_without_a_matching_master() {
        // https://github.com/googlefonts/fontc/issues/2293
        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
axes = ({ name = Weight; tag = wght; });
fontMaster = ({ id = m01; axesValues = (400); });
glyphs = ({ glyphname = zero; layers = (
{ layerId = m01; width = 500; },
{ layerId = brace; associatedMasterId = m01; attr = { coordinates = (500); }; width = 550; },
{ layerId = bracket; associatedMasterId = m01; attr = { axisRules = ({ min = 600; }); }; width = 600; },
{ layerId = orphan; width = 700; },
{ layerId = orphanBrace; associatedMasterId = deleted; attr = { coordinates = (500); }; width = 750; },
{ layerId = orphanBracket; associatedMasterId = deleted; attr = { axisRules = ({ min = 600; }); }; width = 800; }
); });
unitsPerEm = 1000;
}"#,
        )
        .unwrap();
        let glyph = &font.glyphs["zero"];
        assert_eq!(
            glyph
                .layers
                .iter()
                .map(|l| l.layer_id.as_str())
                .collect::<Vec<_>>(),
            ["m01", "brace"]
        );
        assert_eq!(
            glyph
                .bracket_layers
                .iter()
                .map(|l| l.layer_id.as_str())
                .collect::<Vec<_>>(),
            ["bracket"]
        );
    }

    #[test]
    fn v3_format_version() {
        let v3_font = glyphs3_dir().join("MasterNames.glyphs");
        let as_str = std::fs::read_to_string(&v3_font).unwrap();
        assert!(as_str.contains(".formatVersion"), "exists in v3");
        let font = RawFont::load(&v3_font).unwrap();
        // falls back to default
        assert_eq!(font.format_version, FormatVersion::V3);
    }

    fn glyphs4_dir() -> PathBuf {
        testdata_dir().join("glyphs4")
    }

    #[test]
    fn v4_format_version() {
        let font = RawFont::load(&glyphs4_dir().join("WghtVar.glyphs")).unwrap();
        assert_eq!(font.format_version, FormatVersion::V4);
        let font = RawFont::load(&glyphs4_dir().join("WghtVar.glyphspackage")).unwrap();
        assert_eq!(font.format_version, FormatVersion::V4);
    }

    #[test]
    fn unknown_format_version() {
        let err = RawFont::load_from_string("{.formatVersion = 5;}").unwrap_err();
        assert!(err.to_string().contains("'5'"), "{err}");
    }

    /// Glyphs 4 ends feature files with a newline that the v3 code may lack,
    /// so compare feature code without blank lines
    fn trim_feature_code(font: &Font) -> Font {
        let mut font = font.clone();
        for feature in font.features.iter_mut() {
            feature.content = feature
                .content
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n");
        }
        font
    }

    /// Glyphs 4 saves a v3 'circle' gradient as a 'radial' one with both
    /// centers on the circle's and the radius, which depends on the shape's
    /// bounds, made explicit. Rewrite both into one form, without the radius;
    /// fontc's glyphs4_compiles_like_glyphs3 checks it compiles the same.
    fn without_circle_radii(font: &Font) -> Font {
        let mut font = font.clone();
        for glyph in font.glyphs.values_mut() {
            for layer in glyph
                .layers
                .iter_mut()
                .chain(glyph.bracket_layers.iter_mut())
            {
                for shape in layer.shapes.iter_mut() {
                    let attributes = match shape {
                        Shape::Path(p) => &mut p.attributes,
                        Shape::Component(c) => &mut c.attributes,
                    };
                    let Some(gradient) = attributes.gradient.as_mut() else {
                        continue;
                    };
                    match gradient.style.as_str() {
                        "circle" => {
                            gradient.style = "radial".into();
                            gradient.end = gradient.start.clone();
                            gradient.start_radius = Some(0.0.into());
                        }
                        "radial" => gradient.end_radius = None,
                        _ => (),
                    }
                }
            }
        }
        font
    }

    /// Each glyphs4 fixture is its glyphs3 twin saved as format 4 by Glyphs
    /// 4.1.1; they must load the same, but for what that save changes.
    fn assert_load_v3_matches_load_v4(v3_name: &str, v4_name: &str) {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let g3 = Font::load(&glyphs3_dir().join(v3_name)).unwrap();
        let mut g4 = Font::load(&glyphs4_dir().join(v4_name)).unwrap();
        assert_eq!(
            (g3.format_version, g4.format_version),
            (FormatVersion::V3, FormatVersion::V4)
        );
        // the source format is of course expected to differ
        g4.format_version = FormatVersion::V3;
        // Glyphs records when it saved the file
        assert!(g3.date.is_none() && g4.date.is_some());
        g4.date = None;
        // Glyphs 4 saves the made-up near-black palette colors of
        // COLRv0-2layers, (1,2,3,4) etc., as grey with the same alpha; its own
        // export of the two files differs the same way, in CPAL
        if let (Some(p3), Some(p4)) = (
            &g3.custom_parameters.color_palettes,
            &mut g4.custom_parameters.color_palettes,
        ) {
            let alphas = |p: &Vec<Vec<Color>>| -> Vec<Vec<i64>> {
                p.iter().map(|p| p.iter().map(|c| c.a).collect()).collect()
            };
            assert_eq!(alphas(p3), alphas(p4));
            assert!(p4.iter().flatten().all(|c| c.r == c.g && c.g == c.b));
            *p4 = p3.clone();
        }
        assert_fonts_equal(
            &without_circle_radii(&trim_feature_code(&g3)),
            &without_circle_radii(&trim_feature_code(&g4)),
            &format!("g3 vs g4: {v3_name} vs {v4_name}"),
        );
    }

    #[rstest]
    #[case::wght_var("WghtVar.glyphs", "WghtVar.glyphs")]
    #[case::wght_var_package("WghtVar.glyphspackage", "WghtVar.glyphspackage")]
    #[case::instances("WghtVar_Instances.glyphs", "WghtVar_Instances.glyphs")]
    #[case::instances_package("WghtVar_Instances.glyphspackage", "WghtVar_Instances.glyphspackage")]
    #[case::features_package(
        "WghtVarWithStylisticSet.glyphs",
        "WghtVarWithStylisticSet.glyphspackage"
    )]
    #[case::classes_and_prefixes_package("Oswald-AE-comb.glyphs", "Oswald-AE-comb.glyphspackage")]
    #[case::intermediate_layer("IntermediateLayer.glyphs", "IntermediateLayer.glyphs")]
    #[case::bracket_layer(
        "LibreFranklin-bracketlayer.glyphs",
        "LibreFranklin-bracketlayer.glyphs"
    )]
    #[case::palettes("COLRv0-2layers.glyphs", "COLRv0-2layers.glyphs")]
    #[case::solid_colors("COLRv1-solid.glyphs", "COLRv1-solid.glyphs")]
    #[case::gradients("COLRv1-gradient.glyphs", "COLRv1-gradient.glyphs")]
    fn read_3_and_4(#[case] v3_name: &str, #[case] v4_name: &str) {
        assert_load_v3_matches_load_v4(v3_name, v4_name);
    }

    #[test]
    fn v4_package_reads_feature_files_and_kerning() {
        let font = Font::load(&glyphs4_dir().join("Oswald-AE-comb.glyphspackage")).unwrap();
        let pkg = glyphs4_dir().join("Oswald-AE-comb.glyphspackage");
        assert!(pkg.join("features/@Uppercase.fea").is_file());
        assert!(pkg.join("features/_Languagesystems.fea").is_file());
        assert!(pkg.join("kerning.plist").is_file());
        let fontinfo = std::fs::read_to_string(pkg.join("fontinfo.plist")).unwrap();
        assert!(!fontinfo.contains("kerningLTR") && !fontinfo.contains("code ="));
        assert!(font.features[0].content.contains("@Uppercase = [ A Aacute"));
        assert!(
            font.features[1]
                .content
                .contains("languagesystem DFLT dflt;")
        );
        assert!(!font.kerning_ltr.0.is_empty());
    }

    #[test]
    fn v4_instance_name_from_style_names() {
        let font = Font::load(&glyphs4_dir().join("WghtVar_Instances.glyphs")).unwrap();
        assert_eq!(
            font.instances
                .iter()
                .map(|i| i.name.as_str())
                .collect::<Vec<_>>(),
            ["Regular", "Bold"]
        );
    }

    /// A minimal v4 font with two masters, m01 at wght=400 and m02 at 700,
    /// and one glyph 'a' with the given layers.
    fn v4_font(layers: &str, extra: &str) -> String {
        format!(
            r#"{{
.formatVersion = 4;
axes = (
{{
names = (
{{
language = DEU;
value = Gewicht;
}},
{{
language = dflt;
value = Weight;
}},
);
tag = wght;
}},
);
fontMaster = (
{{
axesValues = (400,);
id = m01;
name = Regular;
}},
{{
axesValues = (700,);
id = m02;
name = Bold;
}},
);
glyphs = (
{{
glyphname = a;
layers = (
{layers}
);
}},
);
properties = (
{{
key = familyNames;
values = (
{{
language = dflt;
value = "Four Sans";
}},
);
}},
);
unitsPerEm = 1000;
{extra}
}}"#
        )
    }

    fn layer(id: &str, extra: &str, nodes: &str) -> String {
        format!(
            "{{\n{extra}\nlayerId = {id};\nshapes = (\n{{\nclosed = 1;\nnodes = (\n{nodes}\n);\n}},\n);\nwidth = 500;\n}},"
        )
    }

    const SQUARE: &str = "(0,0,l),\n(100,0,l),\n(100,100,l),\n(0,100,l),";

    fn two_master_font(m01_nodes: &str, extra_layers: &str, extra: &str) -> String {
        let layers = format!(
            "{}\n{}\n{extra_layers}",
            layer("m01", "", m01_nodes),
            layer("m02", "", SQUARE)
        );
        v4_font(&layers, extra)
    }

    #[test]
    fn v4_family_and_axis_names() {
        let font = Font::load_from_string(&two_master_font(SQUARE, "", "")).unwrap();
        assert_eq!(font.axes[0].name, "Weight");
        assert_eq!(
            font.all_names.get("familyNames").unwrap()[0],
            ("dflt".to_string(), "Four Sans".to_string())
        );
    }

    #[test]
    fn v4_node_modifiers() {
        // smooth, orientation and lock modifiers are accepted, and only smooth matters
        let nodes = "(0,0,lsRX),\n(100,0,lC),\n(100,100,lX),\n(0,100,lR),";
        let font = Font::load_from_string(&two_master_font(nodes, "", "")).unwrap();
        let Shape::Path(path) = &font.glyphs["a"].layers[0].shapes[0] else {
            panic!("expected a path");
        };
        assert_eq!(
            path.nodes.iter().map(|n| n.node_type).collect::<Vec<_>>(),
            [
                NodeType::LineSmooth,
                NodeType::Line,
                NodeType::Line,
                NodeType::Line
            ]
        );
        assert_eq!(
            path.to_points(),
            [(0., 0.), (100., 0.), (100., 100.), (0., 100.)].map(Point::from)
        );
    }

    #[rstest]
    #[case::quartic("u", "a quartic curve")]
    #[case::hobby("h", "a Hobby curve")]
    #[case::spiral("rs", "a Raph Levien spiral")]
    #[case::mid_path_move("m", "a move that does not start an open path")]
    #[case::smooth_offcurve("os", "unknown node type 'os'")]
    #[case::garbage("z", "unknown node type 'z'")]
    fn v4_uncompilable_node_types_name_glyph_and_layer(#[case] token: &str, #[case] what: &str) {
        let nodes = format!("(0,0,l),\n(100,0,{token}),\n(100,100,l),\n(0,100,l),");
        let err = Font::load_from_string(&two_master_font(&nodes, "", "")).unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(&err, Error::BadLayer { glyph, layer, .. } if glyph == "a" && layer == "m01"),
            "{msg}"
        );
        assert!(
            msg.contains("node 1 at (100, 0)") && msg.contains(what),
            "{msg}"
        );
    }

    #[test]
    fn v4_node_tuples() {
        for (raw, has_attrs) in [
            ("(1,2,l)", false),
            ("(1,2,l,)", false),
            ("(1,2,c,{hoi = {wght = {ip = (3,4);};};})", true),
            ("(1,2,c,{name = hr00;},)", true),
        ] {
            let node = RawNode::parse_plist(raw).unwrap();
            assert_eq!(node.pt, Point::new(1.0, 2.0), "{raw}");
            assert_eq!(node.attrs.is_some(), has_attrs, "{raw}");
        }
        assert!(
            RawNode::parse_plist("(1,2,c,{hoi = {};})")
                .unwrap()
                .has_hoi()
        );
        assert!(RawNode::parse_plist("(1,2,l").is_err());
    }

    #[test]
    fn v4_move_starts_open_path() {
        let layers = format!(
            "{{\nlayerId = m01;\nshapes = (\n{{\nclosed = 0;\nnodes = (\n(0,0,m),\n(100,0,l),\n);\n}},\n);\nwidth = 500;\n}},\n{}",
            layer("m02", "", SQUARE)
        );
        let font = Font::load_from_string(&v4_font(&layers, "")).unwrap();
        let Shape::Path(path) = &font.glyphs["a"].layers[0].shapes[0] else {
            panic!("expected a path");
        };
        assert_eq!(path.nodes[0].node_type, NodeType::Line);
    }

    #[test]
    fn v4_tangent_node_is_harmonized() {
        // A tangent node between two cubics whose outer handles sit 100 and
        // 25 units from the line through the inner handles: G2 continuity puts
        // it sqrt(100) / (sqrt(100) + sqrt(25)) = 2/3 of the way along.
        let nodes = "(0,0,l),\n(0,100,o),\n(100,200,o),\n(200,200,ct),\n(300,200,o),\n(400,225,o),\n(400,0,c),";
        let font = Font::load_from_string(&two_master_font(nodes, "", ""))
            .unwrap_or_else(|e| panic!("{e}"));
        let Shape::Path(path) = &font.glyphs["a"].layers[0].shapes[0] else {
            panic!("expected a path");
        };
        assert_eq!(path.nodes[3].node_type, NodeType::CurveSmooth);
        let expected = Point::new(100.0 + 200.0 * 2.0 / 3.0, 200.0);
        assert!(
            (path.nodes[3].pt - expected).hypot() < 1e-9,
            "{:?}",
            path.nodes[3].pt
        );
        // everything else stays put
        assert_eq!(path.nodes[2].pt, Point::new(100.0, 200.0));
        assert_eq!(path.nodes[4].pt, Point::new(300.0, 200.0));
    }

    #[test]
    fn v4_tangent_node_next_to_a_line_stays() {
        let nodes = "(0,0,lt),\n(100,0,l),\n(100,100,l),\n(0,100,l),";
        let font = Font::load_from_string(&two_master_font(nodes, "", "")).unwrap();
        let Shape::Path(path) = &font.glyphs["a"].layers[0].shapes[0] else {
            panic!("expected a path");
        };
        assert_eq!(path.nodes[0].pt, Point::ZERO);
        assert_eq!(path.nodes[0].node_type, NodeType::LineSmooth);
    }

    #[test]
    fn v4_inactive_master_is_dropped() {
        let source = two_master_font(SQUARE, "", "").replace("id = m02;", "active = 0;\nid = m02;");
        let font = Font::load_from_string(&source).unwrap();
        assert_eq!(
            font.masters
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["m01"]
        );
        assert_eq!(font.glyphs["a"].layers.len(), 1);
    }

    #[test]
    fn v4_inactive_master_keeps_intermediate_layers() {
        let brace = layer(
            "brace",
            "associatedMasterId = m02;\nattr = {\ncoordinates = (550);\n};",
            SQUARE,
        );
        let source =
            two_master_font(SQUARE, &brace, "").replace("id = m02;", "active = 0;\nid = m02;");
        let font = Font::load_from_string(&source).unwrap();
        let layers = &font.glyphs["a"].layers;
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[1].associated_master_id.as_deref(), Some("m01"));
    }

    #[test]
    fn v4_all_masters_inactive() {
        let source = two_master_font(SQUARE, "", "")
            .replace("id = m01;", "active = 0;\nid = m01;")
            .replace("id = m02;", "active = 0;\nid = m02;");
        assert!(Font::load_from_string(&source).is_err());
    }

    #[test]
    fn v4_inactive_layers_are_dropped() {
        let brace = layer(
            "brace",
            "active = 0;\nassociatedMasterId = m01;\nattr = {\ncoordinates = (550);\n};",
            SQUARE,
        );
        let bracket = layer(
            "bracket",
            "active = 0;\nassociatedMasterId = m01;\nattr = {\naxisRules = ({min = 600;});\n};",
            SQUARE,
        );
        let source = two_master_font(SQUARE, &format!("{brace}\n{bracket}"), "");
        let font = Font::load_from_string(&source).unwrap();
        let glyph = &font.glyphs["a"];
        assert_eq!(glyph.layers.len(), 2);
        assert!(glyph.bracket_layers.is_empty());
    }

    #[test]
    fn v4_default_coordinate() {
        // "-" is the default for that axis, i.e. the default master's location
        let brace = layer(
            "brace",
            "associatedMasterId = m02;\nattr = {\ncoordinates = (\"-\");\n};",
            SQUARE,
        );
        let source = two_master_font(SQUARE, &brace, "");
        let font = Font::load_from_string(&source).unwrap();
        assert_eq!(
            font.glyphs["a"].layers[2].attributes.coordinates,
            [OrderedFloat(400.0)]
        );
    }

    #[test]
    fn v4_contextual_kerning_is_ignored() {
        let source = two_master_font(
            SQUARE,
            "",
            "kerningContext = {\n\"a a\" = {\nm01 = -10;\n};\n};",
        );
        Font::load_from_string(&source).unwrap();
    }

    #[test]
    fn v4_feature_file_outside_a_package() {
        let source = two_master_font(
            SQUARE,
            "",
            "features = (\n{\nfile = calt.fea;\ntag = calt;\n},\n);",
        );
        let err = Font::load_from_string(&source).unwrap_err();
        assert!(err.to_string().contains("calt"), "{err}");
    }

    #[rstest]
    #[case::hidden("attr = {\nhidden = 1;\n};", "hidden shapes")]
    #[case::mask("attr = {\nmask = 1;\n};", "subtracting mask")]
    #[case::palette_ref("attr = {\nfillColor = (p,2,1);\n};", "palette color references")]
    #[case::conic(
        "attr = {\ngradient = {\ncolors = (\n((1,0,0,1),0),\n((0,0,1,1),1),\n);\ntype = conic;\n};\n};",
        "conic gradients"
    )]
    #[case::radial_without_end_radius(
        "attr = {\ngradient = {\ncolors = (\n((1,0,0,1),0),\n((0,0,1,1),1),\n);\nstart = (0.5,0.5);\nend = (0.5,0.5);\ntype = radial;\n};\n};",
        "without endRadius"
    )]
    #[case::negative_radius(
        "attr = {\ngradient = {\ncolors = (\n((1,0,0,1),0),\n((0,0,1,1),1),\n);\nendRadius = -0.5;\nstart = (0.5,0.5);\nend = (0.5,0.5);\ntype = radial;\n};\n};",
        "must not be negative"
    )]
    fn v4_unsupported_shape_attributes(#[case] attr: &str, #[case] issue: &str) {
        let layers = format!(
            "{{\nlayerId = m01;\nshapes = (\n{{\n{attr}\nclosed = 1;\nnodes = (\n{SQUARE}\n);\n}},\n);\nwidth = 500;\n}},\n{}",
            layer("m02", "", SQUARE)
        );
        let err = Font::load_from_string(&v4_font(&layers, "")).unwrap_err();
        assert!(matches!(err, Error::BadLayer { .. }), "{err}");
        assert!(err.to_string().contains(issue), "{err}");
    }

    #[test]
    fn v4_images_and_shape_groups_draw_nothing() {
        let layers = format!(
            "{{\nlayerId = m01;\nshapes = (\n{{\ngroupId = g1;\n}},\n{{\nimagePath = \"a.png\";\n}},\n{{\nattr = {{\ngroup = g1;\n}};\nclosed = 1;\nnodes = (\n{SQUARE}\n);\n}},\n);\nwidth = 500;\n}},\n{}",
            layer("m02", "", SQUARE)
        );
        let font = Font::load_from_string(&v4_font(&layers, "")).unwrap();
        assert_eq!(font.glyphs["a"].layers[0].shapes.len(), 1);
    }

    #[test]
    fn v4_smart_glyph_axes() {
        let source = two_master_font(SQUARE, "", "").replace(
            "glyphname = a;",
            "axes = (\n{\nname = Height;\ntag = hght;\n},\n);\nglyphname = a;",
        );
        let err = Font::load_from_string(&source).unwrap_err();
        assert!(err.to_string().contains("Smart Glyph axes"), "{err}");
    }

    #[test]
    fn v4_radial_gradient() {
        let attr = "attr = {\ngradient = {\ncolors = (\n((1,0,0,1),0),\n((0,0,1,1),1),\n);\nangle = 30;\nend = (0.6,0.7);\nendRadius = 0.6;\nstart = (0.3,0.3);\nstartRadius = 0.1;\ntype = radial;\n};\n};";
        let layers = format!(
            "{{\nlayerId = m01;\nshapes = (\n{{\n{attr}\nclosed = 1;\nnodes = (\n{SQUARE}\n);\n}},\n);\nwidth = 500;\n}},\n{}",
            layer("m02", "", SQUARE)
        );
        let font = Font::load_from_string(&v4_font(&layers, "")).unwrap();
        let gradient = font.glyphs["a"].layers[0].shapes[0]
            .attributes()
            .gradient
            .clone()
            .unwrap();
        assert_eq!(
            (
                gradient.style.as_str(),
                gradient.start,
                gradient.end,
                gradient.start_radius,
                gradient.end_radius
            ),
            (
                "radial",
                vec![OrderedFloat(0.3), OrderedFloat(0.3)],
                vec![OrderedFloat(0.6), OrderedFloat(0.7)],
                Some(OrderedFloat(0.1)),
                Some(OrderedFloat(0.6))
            )
        );
    }

    #[test]
    fn v4_float_colors() {
        let font = Font::load(&glyphs4_dir().join("COLRv1-solid.glyphs")).unwrap();
        let colors: Vec<_> = font
            .glyphs
            .values()
            .flat_map(|g| g.layers.iter())
            .flat_map(|l| l.shapes.iter())
            .filter_map(|s| s.attributes().fill_color)
            .collect();
        assert!(
            colors.contains(&Color::rgba(177, 216, 243, 255)),
            "{colors:?}"
        );
    }

    fn axis_map(points: &[(f64, f64)]) -> AxisUserToDesignMap {
        AxisUserToDesignMap(
            points
                .iter()
                .map(|(u, d)| (OrderedFloat(*u), OrderedFloat(*d)))
                .collect(),
        )
    }

    #[rstest]
    // each master is extended along the segment on its side
    #[case(
        &[(400.0, 50.0), (700.0, 100.0), (800.0, 150.0)],
        (10.0, 160.0),
        Some(&[(400.0, 50.0), (700.0, 100.0), (800.0, 150.0), (160.0, 10.0), (820.0, 160.0)][..])
    )]
    // both masters are beyond the same end, along the same segment
    #[case(
        &[(400.0, 50.0), (700.0, 100.0), (800.0, 150.0)],
        (10.0, 50.0),
        Some(&[(400.0, 50.0), (700.0, 100.0), (800.0, 150.0), (160.0, 10.0)][..])
    )]
    // all the points are beyond the masters, so none would be kept
    #[case(&[(400.0, 50.0), (700.0, 100.0), (800.0, 150.0)], (10.0, 20.0), None)]
    // a single point has no segment
    #[case(&[(400.0, 100.0)], (50.0, 100.0), None)]
    // a decreasing mapping is extended the same way
    #[case(
        &[(400.0, 100.0), (300.0, 150.0)],
        (50.0, 200.0),
        Some(&[(400.0, 100.0), (300.0, 150.0), (500.0, 50.0), (200.0, 200.0)][..])
    )]
    // the segment is flat
    #[case(&[(400.0, 100.0), (700.0, 100.0)], (50.0, 100.0), None)]
    // out of the valid weight range
    #[case(&[(400.0, 90.0), (900.0, 100.0)], (90.0, 190.0), None)]
    #[case(&[(100.0, 50.0), (400.0, 100.0)], (0.0, 100.0), None)]
    fn extend_axis_map_to_masters(
        #[case] mapping: &[(f64, f64)],
        #[case] (min, max): (f64, f64),
        #[case] expected: Option<&[(f64, f64)]>,
    ) {
        assert_eq!(
            axis_map(mapping).extended_to_masters("wght", OrderedFloat(min), OrderedFloat(max)),
            expected.map(axis_map)
        );
    }

    #[test]
    fn meta_table_splits_and_trims_scriptlangtags() {
        let font = Font::load(&glyphs3_dir().join("MetaTableSpacedTags.glyphs")).unwrap();
        let meta = font
            .custom_parameters
            .meta_table
            .as_ref()
            .expect("meta table");
        // glyphsLib (custom_params.py:to_ufo_meta_table) splits on commas, strips
        // each item and drops empty ones; fontc must agree or the compiled
        // 'meta' table differs between fontmake and fontc.
        assert_eq!(meta.dlng, ["Latn", "Am", "Tig", "Tir", "sgw"]);
        assert_eq!(meta.slng, ["Latn", "Am", "Tig", "Tir", "sgw"]);
    }

    #[test]
    fn meta_table_ignores_empty_segments() {
        let plist = Plist::parse(
            r#"(
                { data = "Latn,, Am ,"; tag = dlng; },
                { data = ""; tag = slng; }
            )"#,
        )
        .unwrap();
        let meta = MetaTableValues::from_plist(&plist).unwrap();
        assert_eq!(meta.dlng, ["Latn", "Am"]);
        assert!(meta.slng.is_empty());
    }

    #[test]
    fn glyphs3_named_and_numeric_instance_classes() {
        // Named and numeric classes both parse to the same numbers...
        let path = glyphs3_dir().join("InstanceClasses.glyphs");
        let mut raw = RawFont::load(&path).unwrap();
        raw.normalize_instance_classes().unwrap();
        let axes = raw.axes.clone();
        let instances: Vec<_> = raw
            .instances
            .iter_mut()
            .map(|instance| Instance::new(&axes, instance, false, true).unwrap())
            .collect();
        let mut by_classes = UserToDesignMapping(BTreeMap::new());
        by_classes.add_instance_mappings(&instances);
        assert_eq!(
            by_classes.get("Weight"),
            Some(&AxisUserToDesignMap(vec![
                (OrderedFloat(600.0), OrderedFloat(60.0)),
                (OrderedFloat(650.0), OrderedFloat(70.0)),
            ]))
        );
        assert_eq!(
            by_classes.get("Width"),
            Some(&AxisUserToDesignMap(vec![
                (OrderedFloat(75.0), OrderedFloat(80.0)),
                (OrderedFloat(100.0), OrderedFloat(90.0)),
            ]))
        );

        // ...but in a Glyphs 3 source they're only OS/2 values: without "Axis
        // Location" the axes are user == design, as Glyphs itself exports them
        let font = Font::load(&path).unwrap();
        for axis in ["Weight", "Width"] {
            assert!(
                font.axis_mappings.get(axis).is_none_or(|m| m.is_identity()),
                "{axis}: {:?}",
                font.axis_mappings.get(axis)
            );
        }
    }

    #[test]
    fn loads_stat_instance_metadata() {
        let font = Font::load(&glyphs3_dir().join("StatInstanceMetadata.glyphs")).unwrap();

        let bold_italic = &font.instances[0];
        assert!(bold_italic.is_bold);
        assert!(bold_italic.is_italic);
        assert_eq!(bold_italic.custom_parameters.export_stat_table, Some(false));
        assert_eq!(
            bold_italic.custom_parameters.elidable_stat_axis_value_names,
            ["Regular", "Regular"]
        );
        assert_eq!(
            bold_italic.custom_parameters.style_names_as_stat_entries,
            ["Bold", "Bold Italic"]
        );

        let upright = &font.instances[1];
        assert!(!upright.is_bold);
        assert!(!upright.is_italic);
    }

    #[test]
    fn test_glyphs3_node() {
        let node: Node = Node::parse_plist("(354, 183, l)").unwrap();
        assert_eq!(
            Node {
                node_type: crate::NodeType::Line,
                pt: super::Point { x: 354.0, y: 183.0 }
            },
            node
        );
    }

    #[test]
    fn test_glyphs2_node() {
        let node: Node = Node::parse_plist("\"354 183 LINE\"").unwrap();
        assert_eq!(
            Node {
                node_type: crate::NodeType::Line,
                pt: super::Point { x: 354.0, y: 183.0 }
            },
            node
        );
    }

    #[test]
    fn test_glyphs3_node_userdata() {
        let node = Node::parse_plist("(354, 183, l,{name = hr00;})").unwrap();
        assert_eq!(
            Node {
                node_type: crate::NodeType::Line,
                pt: super::Point { x: 354.0, y: 183.0 }
            },
            node
        );
    }

    #[test]
    fn test_glyphs2_node_userdata() {
        let node = Node::parse_plist("\"354 183 LINE {name=duck}\"").unwrap();
        assert_eq!(
            Node {
                node_type: crate::NodeType::Line,
                pt: super::Point { x: 354.0, y: 183.0 }
            },
            node
        );
    }

    // unquoted infinity likes to parse as a float which is suboptimal for glyph names. Survive.
    // Observed on Work Sans and Lexend.
    #[test]
    fn survive_unquoted_infinity() {
        // Read a minimal glyphs file that reproduces the error
        Font::load(&glyphs3_dir().join("infinity.glyphs")).unwrap();
    }

    fn assert_wght_var_metrics(font: &Font) {
        let default_master = font.default_master();
        assert_eq!(737.0, default_master.ascender().unwrap());
        assert_eq!(-42.0, default_master.descender().unwrap());
    }

    #[test]
    fn read_wght_var_2_metrics() {
        assert_wght_var_metrics(&Font::load(&glyphs2_dir().join("WghtVar.glyphs")).unwrap());
    }

    #[test]
    fn read_wght_var_3_metrics() {
        assert_wght_var_metrics(&Font::load(&glyphs3_dir().join("WghtVar.glyphs")).unwrap());
    }

    /// A source that lists its own axes has asked for them, whatever they do.
    #[test]
    fn a_source_that_names_its_axes_declares_them() {
        // an "Axes" custom parameter, and a v3 `axes` list, that aren't the defaults
        for path in [
            glyphs2_dir().join("WghtVar.glyphs"),
            glyphs3_dir().join("WghtVar.glyphs"),
            glyphs2_dir().join("WghtVar_PointAxis.glyphs"),
        ] {
            assert!(Font::load(&path).unwrap().declares_axes, "{path:?}");
        }
    }

    /// Falling back to the defaults - which every Glyphs 2 source without an "Axes"
    /// parameter does - is not asking for anything.
    #[test]
    fn a_source_with_the_default_axes_declares_nothing() {
        let font = Font::load(&glyphs2_dir().join("WghtVar_ImplicitAxes.glyphs")).unwrap();
        assert!(!font.declares_axes);
        assert_eq!(
            vec!["wght", "wdth", "XXXX"],
            font.axes.iter().map(|a| a.tag.as_str()).collect::<Vec<_>>(),
            "the source gets the three default axis slots regardless"
        );
    }

    /// So far we don't have any package-only examples
    enum LoadCompare {
        Glyphs,
        GlyphsAndPackage,
    }

    /// Asserts that two Font structs are equal, excluding localized name entries.
    /// This is useful for comparing v2 and v3 Glyphs files where localized names
    /// may differ due to format changes. Only default (dflt/default/ENG) names are compared.
    fn assert_fonts_equal_sans_localized_names(f1: &Font, f2: &Font, context: &str) {
        let mut f1_clone = f1.clone();
        let mut f2_clone = f2.clone();
        // the source format is of course expected to differ
        f2_clone.format_version = f1_clone.format_version;
        // Filter all_names to keep only default entries (dflt/default/ENG)
        for all_names in [&mut f1_clone.all_names, &mut f2_clone.all_names] {
            for values in all_names.values_mut() {
                values.retain(|(lang, _)| matches!(lang.as_str(), "dflt" | "default" | "ENG"));
            }
        }
        assert_eq!(f1_clone, f2_clone, "{context}");
    }

    /// Asserts that two Font structs are equal, including localized name entries.
    /// This is useful for comparing two v3 Glyphs files where all fields should match.
    fn assert_fonts_equal(f1: &Font, f2: &Font, context: &str) {
        assert_eq!(f1, f2, "{context}");
    }

    /// Dump a parsed font to a temp file, handy if troubleshooting.
    fn dump_font(name: &str, font: &Font) {
        let path = std::env::temp_dir().join(format!("{name}.txt"));
        std::fs::write(path, format!("{font:#?}")).unwrap();
    }

    fn assert_load_v2_matches_load_v3(name: &str, compare: LoadCompare) {
        assert_load_v2_matches_load_v3_but(name, compare, |_| ());
    }

    /// As [`assert_load_v2_matches_load_v3`] for a source whose user space is
    /// read off its instances' weight classes: glyphsLib's reading, which only the
    /// Glyphs 2 twin gets. The Glyphs 3 twins are user == design instead, and
    /// otherwise match.
    fn assert_load_v2_matches_load_v3_but_class_mappings(name: &str, compare: LoadCompare) {
        assert_load_v2_matches_load_v3_but(name, compare, |(g2, g3)| {
            assert!(
                g3.axis_mappings.0.values().all(|m| m.is_identity()),
                "{:?}",
                g3.axis_mappings
            );
            g3.axis_mappings = g2.axis_mappings.clone();
            for (i2, i3) in g2.instances.iter().zip(g3.instances.iter_mut()) {
                assert!(i3.axis_mappings.is_empty(), "{:?}", i3.axis_mappings);
                i3.axis_mappings = i2.axis_mappings.clone();
            }
        });
    }

    fn assert_load_v2_matches_load_v3_but(
        name: &str,
        compare: LoadCompare,
        reconcile: impl Fn((&mut Font, &mut Font)),
    ) {
        let has_package = matches!(compare, LoadCompare::GlyphsAndPackage);
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let filename = format!("{name}.glyphs");
        let pkgname = format!("{name}.glyphspackage");
        let g2_file = glyphs2_dir().join(filename.clone());
        let g3_file = glyphs3_dir().join(filename.clone());
        let mut g2 = Font::load(&g2_file).unwrap();
        let mut g3 = Font::load(&g3_file).unwrap();
        reconcile((&mut g2, &mut g3));

        dump_font(&format!("{name}-g2.glyphs"), &g2);
        dump_font(&format!("{name}-g3.glyphs"), &g3);

        assert_fonts_equal_sans_localized_names(
            &g2,
            &g3,
            &format!("g2 vs g3: {g2_file:?} vs {g3_file:?}"),
        );

        if has_package {
            let mut g2_pkg = Font::load(&glyphs2_dir().join(pkgname.clone())).unwrap();
            let mut g3_pkg = Font::load(&glyphs3_dir().join(pkgname.clone())).unwrap();
            reconcile((&mut g2_pkg, &mut g3_pkg));

            dump_font(&format!("{name}-g2.glyphspackage"), &g2_pkg);
            dump_font(&format!("{name}-g3.glyphspackage"), &g3_pkg);

            assert_fonts_equal_sans_localized_names(&g2_pkg, &g3_pkg, "g2_pkg vs g3_pkg");
            assert_fonts_equal(&g3_pkg, &g3, "g3_pkg vs g3");
        }
    }

    #[test]
    fn read_wght_var_2_and_3() {
        assert_load_v2_matches_load_v3("WghtVar", LoadCompare::GlyphsAndPackage);
    }

    #[test]
    fn read_wght_var_avar_2_and_3() {
        assert_load_v2_matches_load_v3_but_class_mappings(
            "WghtVar_Avar",
            LoadCompare::GlyphsAndPackage,
        );
    }

    #[test]
    fn read_wght_var_instances_2_and_3() {
        assert_load_v2_matches_load_v3_but_class_mappings(
            "WghtVar_Instances",
            LoadCompare::GlyphsAndPackage,
        );
    }

    #[test]
    fn read_wght_var_os2_2_and_3() {
        assert_load_v2_matches_load_v3("WghtVar_OS2", LoadCompare::GlyphsAndPackage);
    }

    #[test]
    fn read_wght_var_anchors_2_and_3() {
        assert_load_v2_matches_load_v3("WghtVar_Anchors", LoadCompare::GlyphsAndPackage);
    }

    #[test]
    fn read_infinity_2_and_3() {
        assert_load_v2_matches_load_v3("infinity", LoadCompare::GlyphsAndPackage);
    }

    #[test]
    fn read_wght_var_noexport_2_and_3() {
        assert_load_v2_matches_load_v3("WghtVar_NoExport", LoadCompare::Glyphs);
    }

    #[test]
    fn read_master_names_2_and_3() {
        assert_load_v2_matches_load_v3("MasterNames", LoadCompare::Glyphs);
    }

    #[test]
    fn read_master_names_with_italic_2_and_3() {
        assert_load_v2_matches_load_v3("MasterNames-Italic", LoadCompare::Glyphs);
    }

    fn only_shape_in_only_layer<'a>(font: &'a Font, glyph_name: &str) -> &'a Shape {
        let glyph = font.glyphs.get(glyph_name).unwrap();
        assert_eq!(1, glyph.layers.len());
        assert_eq!(1, glyph.layers[0].shapes.len());
        &glyph.layers[0].shapes[0]
    }

    fn check_v2_to_v3_transform(glyphs_file: &str, glyph_name: &str, expected: Affine) {
        let g2 = Font::load(&glyphs2_dir().join(glyphs_file)).unwrap();
        let g3 = Font::load(&glyphs3_dir().join(glyphs_file)).unwrap();

        // We're exclusively interested in the transform
        let g2_shape = only_shape_in_only_layer(&g2, glyph_name);
        let g3_shape = only_shape_in_only_layer(&g3, glyph_name);

        let Shape::Component(g2_shape) = g2_shape else {
            panic!("{g2_shape:?} should be a component");
        };
        let Shape::Component(g3_shape) = g3_shape else {
            panic!("{g3_shape:?} should be a component");
        };

        assert_eq!(expected, round(g2_shape.transform, 4));
        assert_eq!(expected, round(g3_shape.transform, 4));
    }

    #[test]
    fn read_transformed_component_2_and_3_uniform_scale() {
        let expected = Affine::new([1.6655, 1.1611, -1.1611, 1.6655, -233.0, -129.0]);
        check_v2_to_v3_transform("Component.glyphs", "comma", expected);
    }

    #[test]
    fn read_transformed_component_2_and_3_nonuniform_scale() {
        let expected = Affine::new([0.8452, 0.5892, -1.1611, 1.6655, -233.0, -129.0]);
        check_v2_to_v3_transform("Component.glyphs", "non_uniform_scale", expected);
    }

    /// A slanted component must load the same from a Glyphs 2 matrix and Glyphs 3 fields.
    ///
    /// Both fixture files were written by Glyphs 3.4.1 (3436) from the same in-memory
    /// font: v3 stores angle=20, scale=(0.8,0.8), slant=(10,0), while v2 stores the
    /// equivalent raw `transform` matrix.
    ///
    /// The rotation makes the case discriminate slant-then-rotate from rotate-then-slant.
    #[test]
    fn read_component_slant_2_and_3() {
        let expected = Affine::new([0.8, 0.2736, -0.1411, 0.7518, 0.0, 0.0]);
        check_v2_to_v3_transform("ComponentSlant.glyphs", "slanted_square", expected);
    }

    /// Parse a Glyphs 3 component plist fragment and return its transform.
    fn component_transform(shape_plist: &str) -> Affine {
        let shape = RawShape::parse_plist(shape_plist)
            .unwrap()
            .build(FormatVersion::V3, "test")
            .unwrap()
            .unwrap();
        let Shape::Component(component) = shape else {
            panic!("{shape:?} should be a component");
        };
        component.transform
    }

    #[test]
    fn parse_component_slant_key() {
        let raw = RawShape::parse_plist(
            r#"
{
ref = A;
pos = (5,21);
scale = (1,0.94);
slant = (-0.7,0);
}
        "#,
        )
        .unwrap();
        assert_eq!(raw.slant, vec![-0.7, 0.0]);
    }

    // Slant is in degrees; the shear factor is its tangent. The component transform is
    // translate * slant * rotate * scale, i.e. a point is scaled, then rotated, then
    // slanted, then translated.
    //
    // Provenance of the expected coefficients: the first tuple comes from the linked
    // glyphsLib#1047 issue thread; the rotated tuple is backed by a Glyphs 3.4.1 round-trip
    // (see the ComponentSlant fixture pair exercised by read_component_slant_2_and_3).
    #[test]
    fn read_component_slant_x_with_scale() {
        let transform = component_transform(
            r#"
{
ref = A;
pos = (5,21);
scale = (1,0.94);
slant = (-0.7,0);
}
        "#,
        );
        assert_eq!(
            round(transform, 9),
            round(
                Affine::new([1.0, 0.0, -0.011484837902484654, 0.94, 5.0, 21.0]),
                9
            )
        );
    }

    #[test]
    fn read_component_slant_with_rotation_and_scale() {
        let transform = component_transform(
            r#"
{
ref = A;
angle = 20;
scale = (0.8,0.8);
slant = (10,0);
}
        "#,
        );
        assert_eq!(
            round(transform, 9),
            round(
                Affine::new([
                    0.8,
                    0.273616114660535,
                    -0.14106158456677195,
                    0.7517540966287268,
                    0.0,
                    0.0
                ]),
                9
            )
        );
    }

    /// Vertical slant lands in the 'b' coefficient as tan(degrees).
    ///
    /// Unlike the two cases above this expectation is derived from the documented
    /// conversion rather than from a Glyphs.app-produced reference file.
    #[test]
    fn read_component_slant_y() {
        let transform = component_transform(
            r#"
{
ref = A;
slant = (0,5);
}
        "#,
        );
        assert_eq!(
            round(transform, 9),
            round(
                Affine::new([1.0, 5f64.to_radians().tan(), 0.0, 1.0, 0.0, 0.0]),
                9
            )
        );
    }

    #[test]
    fn reject_malformed_component_slant() {
        let raw = RawShape::parse_plist(
            r#"
{
ref = A;
slant = (10);
}
        "#,
        )
        .unwrap();
        let result = raw.build(FormatVersion::V3, "test");
        assert!(
            matches!(&result, Err(msg) if msg.starts_with("Bad slant")),
            "{result:?}"
        );
    }

    #[test]
    fn upgrade_2_to_3_with_implicit_axes() {
        let font = Font::load(&glyphs2_dir().join("WghtVar_ImplicitAxes.glyphs")).unwrap();
        assert_eq!(
            font.axes
                .iter()
                .map(|a| a.tag.as_str())
                .collect::<Vec<&str>>(),
            vec!["wght", "wdth", "XXXX"]
        );
    }

    #[test]
    fn understand_v2_style_unquoted_hex_unicode() {
        let font = Font::load(&glyphs2_dir().join("Unicode-UnquotedHex.glyphs")).unwrap();
        assert_eq!(vec![0x1234], font.glyphs.get("name").unwrap().unicode);
        assert_eq!(1, font.glyphs.len());
    }

    #[test]
    fn understand_v2_style_quoted_hex_unicode_sequence() {
        let font = Font::load(&glyphs2_dir().join("Unicode-QuotedHexSequence.glyphs")).unwrap();
        assert_eq!(
            vec![0x2044, 0x200D, 0x2215],
            font.glyphs.get("name").unwrap().unicode,
        );
        assert_eq!(1, font.glyphs.len());
    }

    #[test]
    fn understand_v3_style_unquoted_decimal_unicode() {
        let font = Font::load(&glyphs3_dir().join("Unicode-UnquotedDec.glyphs")).unwrap();
        assert_eq!(vec![182], font.glyphs.get("name").unwrap().unicode);
        assert_eq!(1, font.glyphs.len());
    }

    #[test]
    fn understand_v3_style_unquoted_decimal_unicode_sequence() {
        let font = Font::load(&glyphs3_dir().join("Unicode-UnquotedDecSequence.glyphs")).unwrap();
        assert_eq!(vec![1619, 1764], font.glyphs.get("name").unwrap().unicode);
        assert_eq!(1, font.glyphs.len());
    }

    // The regex that used to rewrite unicode values only matched a value on a
    // line of its own, so a list laid out any other way failed the whole file
    #[rstest]
    #[case::spread_over_lines(
        |s: String| s.replace("unicode = (1619,1764);", "unicode = (
1619,
1764
);"),
        &[1619, 1764]
    )]
    #[case::written_by_plist_to_string(
        |s: String| Plist::parse(&s).unwrap().to_string(),
        &[1619, 1764]
    )]
    #[case::whole_file_on_one_line(|s: String| s.lines().collect::<Vec<_>>().join(" "), &[1619, 1764])]
    #[case::empty_list(|s: String| s.replace("unicode = (1619,1764);", "unicode = ();"), &[])]
    #[case::empty_string(|s: String| s.replace("unicode = (1619,1764);", "unicode = \"\";"), &[])]
    fn understand_unicode_sequence_layouts(
        #[case] rewrite: fn(String) -> String,
        #[case] expected: &[u32],
    ) {
        let raw =
            fs::read_to_string(glyphs3_dir().join("Unicode-UnquotedDecSequence.glyphs")).unwrap();
        assert!(raw.contains("unicode = (1619,1764);"));
        let font = Font::load_from_string(&rewrite(raw)).unwrap();
        assert_eq!(expected, font.glyphs.get("name").unwrap().unicode);
    }

    #[test]
    fn axes_not_hidden() {
        let font = Font::load(&glyphs3_dir().join("WghtVar.glyphs")).unwrap();
        assert_eq!(
            font.axes.iter().map(|a| a.hidden).collect::<Vec<_>>(),
            vec![None]
        );
    }

    #[test]
    fn axis_hidden() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_3master_CustomOrigin.glyphs")).unwrap();
        assert_eq!(
            font.axes.iter().map(|a| a.hidden).collect::<Vec<_>>(),
            vec![Some(true)]
        );
    }

    #[test]
    fn axis_hidden_v2() {
        let font = Font::load(&glyphs2_dir().join("WghtVar_HiddenAxis.glyphs")).unwrap();
        assert_eq!(
            font.axes.iter().map(|a| a.hidden).collect::<Vec<_>>(),
            vec![Some(true)]
        );
    }

    #[test]
    fn vf_origin_single_axis_default() {
        let font = Font::load(&glyphs3_dir().join("WghtVar.glyphs")).unwrap();
        assert_eq!(0, font.default_master_idx);
    }

    #[test]
    fn vf_origin_multi_axis_default() {
        let font = Font::load(&glyphs2_dir().join("WghtVar_ImplicitAxes.glyphs")).unwrap();
        assert_eq!(0, font.default_master_idx);
    }

    #[test]
    fn vf_origin_multi_axis_custom() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_3master_CustomOrigin.glyphs")).unwrap();
        assert_eq!(2, font.default_master_idx);
    }

    #[test]
    fn vf_origin_unquoted_string() {
        // the 'Variable Font Origin' custom parameter has the value `m01`,
        // un un-quoted plist string, which happens to be the default master.id
        // that Glyphs.app assigns to the predefined 'Regular' master that any
        // "New Font" comes with when it is first crated.
        // We just test that we do not crash attempting to parse the unquoted
        // string as an integer.
        let font = Font::load(&glyphs3_dir().join("CustomOrigin.glyphs")).unwrap();
        assert_eq!(1, font.default_master_idx);
    }

    // Glyphs 3 saves 'Variable Font Origin' on the variable font instance, where it
    // overrides the font-level parameter, in either file format
    #[rstest]
    #[case::instance_only(glyphs3_dir().join("WghtVar_3master_InstanceOrigin.glyphs"), 2)]
    #[case::instance_overrides_font(
        glyphs3_dir().join("WghtVar_3master_FontAndInstanceOrigin.glyphs"),
        2
    )]
    #[case::glyphs2(glyphs2_dir().join("WghtVar_InstanceOrigin.glyphs"), 1)]
    fn vf_origin_on_variable_instance(#[case] path: PathBuf, #[case] expected: usize) {
        let font = Font::load(&path).unwrap();
        assert_eq!(expected, font.default_master_idx);
    }

    #[test]
    fn vf_origin_on_inactive_variable_instance_is_ignored() {
        let path = glyphs3_dir().join("WghtVar_3master_FontAndInstanceOrigin.glyphs");
        let raw = std::fs::read_to_string(path).unwrap();
        let raw = raw.replace(
            "name = Regular;\ntype = variable;",
            "exports = 0;\nname = Regular;\ntype = variable;",
        );
        let font = Font::load_from_string(&raw).unwrap();
        // the font-level origin, Thin
        assert_eq!(1, font.default_master_idx);
    }

    #[test]
    fn vf_origin_master_name() {
        // Glyphs also accepts a master name, when no master has that id
        let path = glyphs3_dir().join("WghtVar_3master_InstanceOrigin.glyphs");
        let raw = std::fs::read_to_string(path).unwrap();
        let by_name = raw.replace(
            "value = \"E09E0C54-128D-4FEA-B209-1B70BEFE300B\";",
            "value = Bold;",
        );
        assert_ne!(raw, by_name);
        let font = Font::load_from_string(&by_name).unwrap();
        assert_eq!(2, font.default_master_idx);
    }

    #[rstest]
    #[case::upright("UnnamedMaster.glyphs", "Regular")]
    #[case::italic("UnnamedMaster-Italic.glyphs", "Italic")]
    fn unnamed_v3_master_is_default(#[case] file: &str, #[case] expected: &str) {
        let font = Font::load(&glyphs3_dir().join(file)).unwrap();
        assert_eq!(1, font.default_master_idx);
        assert_eq!(expected, font.masters[1].name);
    }

    #[rstest]
    #[case::base_style_without_regular(
        &[
            "Expanded Thin Italic",
            "Expanded Italic",
            "Expanded Bold Italic",
        ],
        "Expanded Italic"  // is common and exactly matches [1]
    )]
    #[case::base_style_contains_regular(
        &[
            "Regular Foo Bar",
            "Regular Foo Baz",
            "Regular Foo",
        ],
        "Regular Foo" // is common and exactly matches [2]
    )]
    #[case::base_style_with_regular_omitted(
        &[
            "Condensed Thin",
            "Condensed Light",
            "Condensed Regular",
        ],
        // "Condensed" is common and matches "Condensed Regular" when "Regular" is ignored
        "Condensed Regular"
    )]
    // "" is common and matches "Regular when "Regular" is ignored
    #[case::default_to_regular(
        &["Thin", "Light", "Regular", "Medium", "Bold"],
        "Regular"
    )]
    // "" is common, nothing matches, just take the first
    #[case::default_to_first(&["Foo", "Bar", "Baz"], "Foo")]
    fn find_default_master(#[case] master_names: &[&str], #[case] expected: &str) {
        let mut font = RawFont::default();
        for name in master_names {
            let master = RawFontMaster {
                name: Some(name.to_string()),
                ..Default::default()
            };
            font.font_master.push(master);
        }

        let idx = default_master_idx(&mut font);

        assert_eq!(expected, font.font_master[idx].name.as_deref().unwrap());
    }

    #[test]
    fn glyph_order_default_is_file_order() {
        let font = Font::load(&glyphs3_dir().join("WghtVar.glyphs")).unwrap();
        assert_eq!(
            vec![
                "space",
                "exclam",
                "hyphen",
                "bracketleft",
                "bracketright",
                "manual-component"
            ],
            font.glyph_order
        );
    }

    #[test]
    fn glyph_order_override_obeyed() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let font = Font::load(&glyphs3_dir().join("WghtVar_GlyphOrder.glyphs")).unwrap();
        assert_eq!(vec!["hyphen", "space", "exclam"], font.glyph_order);
    }

    #[test]
    fn duplicate_glyph_name_is_error() {
        let result = Font::load(&glyphs3_dir().join("DuplicateGlyphName.glyphs"));
        assert!(
            matches!(&result, Err(Error::DuplicateGlyphName(name)) if name == "a"),
            "{result:?}"
        );
    }

    #[test]
    fn loads_global_axis_mappings_from_glyphs2() {
        let font = Font::load(&glyphs2_dir().join("OpszWghtVar_AxisMappings.glyphs")).unwrap();

        // Did you load the mappings? DID YOU?!
        assert_eq!(
            UserToDesignMapping(BTreeMap::from([
                (
                    "Optical Size".into(),
                    AxisUserToDesignMap(vec![
                        (OrderedFloat(12.0), OrderedFloat(12.0)),
                        (OrderedFloat(72.0), OrderedFloat(72.0))
                    ])
                ),
                (
                    "Weight".into(),
                    AxisUserToDesignMap(vec![
                        (OrderedFloat(100.0), OrderedFloat(40.0)),
                        (OrderedFloat(200.0), OrderedFloat(46.0)),
                        (OrderedFloat(300.0), OrderedFloat(51.0)),
                        (OrderedFloat(400.0), OrderedFloat(57.0)),
                        (OrderedFloat(450.0), OrderedFloat(57.0)), // duplicate value is valid
                        (OrderedFloat(500.0), OrderedFloat(62.0)),
                        (OrderedFloat(600.0), OrderedFloat(68.0)),
                        (OrderedFloat(700.0), OrderedFloat(73.0)),
                    ])
                ),
            ])),
            font.axis_mappings
        );
    }

    #[test]
    fn loads_global_axis_locations_from_glyphs3() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_AxisLocation.glyphs")).unwrap();

        // Did you load the mappings? DID YOU?!
        assert_eq!(
            UserToDesignMapping(BTreeMap::from([(
                "Weight".into(),
                AxisUserToDesignMap(vec![
                    (OrderedFloat(400.0), OrderedFloat(0.0)),
                    (OrderedFloat(500.0), OrderedFloat(8.0)),
                    (OrderedFloat(700.0), OrderedFloat(10.0)),
                    // this comes from the 'SemiBold' instance's 'Axis Location'
                    (OrderedFloat(600.0), OrderedFloat(8.5)),
                    // the 'SemiMedium' instance contains no explict 'Axis Location' so
                    // it doesn't show up (implicit mappings are ignored in this case)
                    // (OrderedFloat(450.0), OrderedFloat(4.0)),
                ])
            ),])),
            font.axis_mappings
        );
    }

    /// glyphsLib reads a user location off each instance's weightClass; Glyphs
    /// doesn't, in a Glyphs 3 source. It exports this one as a 60-132 axis with no
    /// avar (Glyphs 3.5 and 4.1.1 alike), and so do we.
    #[test]
    fn glyphs3_axis_mappings_ignore_instance_weight_classes() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_Avar_From_Instances.glyphs")).unwrap();

        let wght_idx = font.axes.iter().position(|a| a.tag == "wght").unwrap();
        assert_eq!(
            vec![60.0, 80.0, 132.0],
            font.masters
                .iter()
                .map(|m| m.axes_values[wght_idx].into_inner())
                .collect::<Vec<_>>()
        );
        // the default master is the 'Bold' in this test font
        assert_eq!(
            (132.0, 2),
            (
                font.default_master().axes_values[wght_idx].into_inner(),
                font.default_master_idx
            )
        );

        // user == design, at the masters
        assert_eq!(
            UserToDesignMapping(BTreeMap::from([(
                "Weight".into(),
                AxisUserToDesignMap(vec![
                    (OrderedFloat(60.0), OrderedFloat(60.0)),
                    (OrderedFloat(80.0), OrderedFloat(80.0)),
                    (OrderedFloat(132.0), OrderedFloat(132.0)),
                ])
            ),])),
            font.axis_mappings
        );
    }

    #[test]
    fn empty_axis_mappings_falls_back_to_instances() {
        // An empty "Axis Mappings" custom parameter ({}) should be treated as absent,
        // falling back to instance-based mappings. Regression test for
        // https://github.com/googlefonts/fontc/issues/1830
        let base_path = glyphs3_dir().join("WghtVar_Avar_From_Instances.glyphs");
        let raw = std::fs::read_to_string(&base_path).unwrap();
        // Inject an empty Axis Mappings param into the existing customParameters
        let raw = raw.replace(
            "customParameters = (\n{",
            "customParameters = (\n{\nname = \"Axis Mappings\";\nvalue = {};\n},\n{",
        );
        let font = Font::load_from_string(&raw).unwrap();

        // Should produce the same instance-based mappings as the unmodified font
        let font_without = Font::load(&base_path).unwrap();
        assert_eq!(font_without.axis_mappings, font.axis_mappings);
    }

    #[test]
    fn custom_axis_instance_without_axis_location_gets_identity_mapping() {
        // A font with a custom axis (YEAR) where instances lack "Axis Location" CPs
        // should get identity mappings (user = design) for that axis.
        // Regression test for dancoull/ClimateCrisis crash.
        let font = Font::load(&glyphs3_dir().join("CustomAxisNoAxisLocation.glyphs")).unwrap();

        assert_eq!(
            UserToDesignMapping(BTreeMap::from([(
                "Year".into(),
                AxisUserToDesignMap(vec![
                    (OrderedFloat(1979.0), OrderedFloat(1979.0)),
                    (OrderedFloat(2020.0), OrderedFloat(2020.0)),
                    (OrderedFloat(2050.0), OrderedFloat(2050.0)),
                ])
            )])),
            font.axis_mappings
        );
    }

    /// As [`glyphs3_axis_mappings_ignore_instance_weight_classes`], for widthClass:
    /// Glyphs exports this source as a 22-62 axis with no avar.
    #[test]
    fn glyphs3_axis_mappings_ignore_instance_width_classes() {
        let font = Font::load(&glyphs3_dir().join("WdthVar.glyphs")).unwrap();

        assert_eq!(font.axes.len(), 1);
        assert_eq!(font.axes[0].tag, "wdth");
        assert_eq!(
            vec![22.0, 62.0],
            font.masters
                .iter()
                .map(|m| m.axes_values[0].into_inner())
                .collect::<Vec<_>>()
        );
        // the default master is the 'Condensed' in this test font
        assert_eq!(
            (22.0, 0),
            (
                font.default_master().axes_values[0].into_inner(),
                font.default_master_idx
            )
        );
        // user == design, at the masters
        assert_eq!(
            UserToDesignMapping(BTreeMap::from([(
                "Width".into(),
                AxisUserToDesignMap(vec![
                    (OrderedFloat(22.0), OrderedFloat(22.0)),
                    (OrderedFloat(62.0), OrderedFloat(62.0)),
                ])
            ),])),
            font.axis_mappings
        );
    }

    /// A Glyphs 2 source still reads user locations off its instances' classes,
    /// as glyphsLib does.
    #[test]
    fn loads_global_axis_mappings_from_instances_wdth_glyphs2() {
        let font = Font::load(&glyphs2_dir().join("WdthVar.glyphs")).unwrap();

        // Did you load the mappings? DID YOU?!
        assert_eq!(
            UserToDesignMapping(BTreeMap::from([(
                "Width".into(),
                AxisUserToDesignMap(vec![
                    // The "1: Ultra-condensed" instance width class corresponds to a
                    // `wdth` of 50 (user-space), in turn mapped to 22 (design-space).
                    (OrderedFloat(50.0), OrderedFloat(22.0)),
                    // We expect a map 100:41 here, even though the 'Regular' instance's
                    // Width Class property is omitted in the .glyphs source because it
                    // is equal to its default value "5: Medium (normal)" (or wdth=100):
                    // https://github.com/googlefonts/fontc/issues/905
                    (OrderedFloat(100.0), OrderedFloat(41.0)),
                    // The "9: Ultra-expanded" instance width class corresponds to a
                    // `wdth` of 200 (user-space), in turn mapped to 62 (design-space).
                    (OrderedFloat(200.0), OrderedFloat(62.0)),
                ])
            ),])),
            font.axis_mappings
        );
    }

    #[test]
    fn fea_for_class() {
        let font = Font::load(&glyphs2_dir().join("Fea_Class.glyphs")).unwrap();
        assert_eq!(
            vec![
                concat!("# automatic\n", "@Uppercase = [ A B C\n", "];",),
                concat!("@Lowercase = [ a b c\n", "];",),
            ],
            font.features
                .iter()
                .filter_map(|f| f.str_if_enabled())
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn fea_for_prefix() {
        let font = Font::load(&glyphs2_dir().join("Fea_Prefix.glyphs")).unwrap();
        assert_eq!(
            vec![
                "\
# Prefix: Languagesystems
# automatic
languagesystem DFLT dflt;

languagesystem latn dflt;
and more;
",
                "# Prefix: \n# automatic\nthanks for all the fish;",
            ],
            font.features
                .iter()
                .filter_map(|f| f.str_if_enabled())
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn fea_for_feature() {
        let font = Font::load(&glyphs2_dir().join("Fea_Feature.glyphs")).unwrap();
        assert_eq!(
            vec![
                "\
feature aalt {
feature locl;
feature tnum;
} aalt;",
                "\
feature ccmp {
# automatic
lookup ccmp_Other_2 {
  sub @Markscomb' @MarkscombCase by @MarkscombCase;
  sub @MarkscombCase @Markscomb' by @MarkscombCase;
} ccmp_Other_2;

etc;
} ccmp;",
            ],
            font.features
                .iter()
                .filter_map(|f| f.str_if_enabled())
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn fea_order() {
        let font = Font::load(&glyphs2_dir().join("Fea_Order.glyphs")).unwrap();
        assert_eq!(
            vec![
                "@class_first = [ meh\n];",
                "# Prefix: second\nmeh",
                "feature third {\nmeh\n} third;",
            ],
            font.features
                .iter()
                .filter_map(|f| f.str_if_enabled())
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn fea_labels() {
        let font = Font::load(&glyphs3_dir().join("Fea_Labels.glyphs")).unwrap();
        assert_eq!(
            vec![
                concat!(
                    "feature ss01 {\n",
                    "# automatic\n",
                    "featureNames {\n",
                    "  name 3 1 0x0409 \"Test 1\";\n",
                    "  name 3 1 0x0C01 \"اختبار ١\";\n",
                    "};\n",
                    "sub a by a.ss01;\n",
                    "sub b by b.ss01;\n\n",
                    "} ss01;",
                ),
                concat!(
                    "feature ss02 {\n",
                    "featureNames {\n",
                    "  name 3 1 0x0409 \"Test 2\";\n",
                    "};\n",
                    "sub c by c.alt;\n",
                    "} ss02;",
                ),
            ],
            font.features
                .iter()
                .filter_map(|f| f.str_if_enabled())
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn tags_make_excellent_names() {
        let raw = RawFeature {
            tag: Some("aalt".to_string()),
            code: "blah".to_string(),
            ..Default::default()
        };
        assert_eq!("aalt", raw.name().unwrap());
    }

    // Alegreya's ss05 note has a stray trailing quote
    #[test]
    fn legacy_feature_name_is_escaped() {
        let raw = RawFeature {
            tag: Some("ss05".into()),
            notes: Some("Name: a\"b\\c\n".into()),
            ..Default::default()
        };
        assert_eq!(
            raw.feature_names(),
            "featureNames {\nname 3 1 0x409 \"a\\0022b\\005cc\";\n};\n"
        );
    }

    // Alegreya's ss04 note has more lines after the name
    #[test]
    fn legacy_feature_name_is_first_line() {
        let raw = RawFeature {
            tag: Some("ss04".into()),
            notes: Some(
                "Name: Dynamic arrows and triangles\nSecond approximation\nArrows 2\n".into(),
            ),
            ..Default::default()
        };
        assert_eq!(
            raw.feature_names(),
            "featureNames {\nname 3 1 0x409 \"Dynamic arrows and triangles\";\n};\n"
        );
    }

    #[test]
    fn legacy_feature_name_empty_first_line() {
        let raw = RawFeature {
            tag: Some("ss01".into()),
            notes: Some("Name: \nSecond line\n".into()),
            ..Default::default()
        };
        assert_eq!(raw.feature_names(), "");
    }

    #[test]
    fn manual_kern_always_gets_insert_mark() {
        let feature = RawFeature {
            tag: Some("kern".into()),
            ..Default::default()
        };

        assert!(
            feature
                .raw_feature_to_feature()
                .unwrap()
                .content
                .contains("# Automatic Code")
        )
    }

    #[test]
    fn but_automatic_does_not() {
        let feature = RawFeature {
            tag: Some("kern".into()),
            automatic: Some(1),
            ..Default::default()
        };

        assert!(
            !feature
                .raw_feature_to_feature()
                .unwrap()
                .content
                .contains("# Automatic Code")
        )
    }

    #[test]
    fn v2_to_v3_simple_names() {
        let v2 = Font::load(&glyphs2_dir().join("WghtVar.glyphs")).unwrap();
        let v3 = Font::load(&glyphs3_dir().join("WghtVar.glyphs")).unwrap();
        // Compare only default names - v2 and v3 may have different localized entries
        let v2_defaults: BTreeMap<_, _> = v2.default_names().collect();
        let v3_defaults: BTreeMap<_, _> = v3.default_names().collect();
        assert_eq!(v3_defaults, v2_defaults);
    }

    #[test]
    fn v2_to_v3_more_names() {
        let v2 = Font::load(&glyphs2_dir().join("TheBestNames.glyphs")).unwrap();
        let v3 = Font::load(&glyphs3_dir().join("TheBestNames.glyphs")).unwrap();

        // V2 root-level fields (designer, manufacturer, copyright, etc.) are converted
        // to properties format by v2_to_v3_names(), so v2 and v3 should have identical defaults
        let v2_defaults: BTreeMap<_, _> = v2.default_names().collect();
        let v3_defaults: BTreeMap<_, _> = v3.default_names().collect();

        assert_eq!(v2_defaults, v3_defaults);
    }

    #[test]
    fn v2_long_param_names() {
        let v2 = Font::load(&glyphs2_dir().join("LongParamNames.glyphs")).unwrap();
        assert_eq!(v2.get_default_name("vendorID"), Some("DERP"));
        assert_eq!(
            v2.get_default_name("descriptions"),
            Some("legacy description")
        );
        assert_eq!(
            v2.get_default_name("licenseURL"),
            Some("www.example.com/legacy")
        );
        assert_eq!(v2.get_default_name("versionString"), Some("legacy version"));
        assert_eq!(v2.get_default_name("licenses"), Some("legacy license"));
        assert_eq!(v2.get_default_name("uniqueID"), Some("legacy unique id"));
        assert_eq!(
            v2.get_default_name("sampleTexts"),
            Some("legacy sample text")
        );
    }

    #[test]
    fn v2_style_names_in_a_v3_file() {
        let v3_mixed_with_v2 =
            Font::load(&glyphs3_dir().join("TheBestV2NamesInAV3File.glyphs")).unwrap();
        let v3 = Font::load(&glyphs3_dir().join("TheBestNames.glyphs")).unwrap();

        // V3 file with v2-style root-level fields (copyright, designer, etc.) gets those
        // converted to properties format by v2_to_v3_names(), so should match the pure v3 file
        let v3_mixed_defaults: BTreeMap<_, _> = v3_mixed_with_v2.default_names().collect();
        let v3_defaults: BTreeMap<_, _> = v3.default_names().collect();

        assert_eq!(v3_mixed_defaults, v3_defaults);
    }

    #[test]
    fn no_english_names_fallback() {
        // Test file with NO dflt/default/ENG entries, only FRA, DEU, ITA, ESP, JPN
        // This validates that the fallback uses insertion-order first, and not
        // alphabetical first, and that the overlap between default_names() and
        // localized_names() is as intended.
        let font = Font::load(&glyphs3_dir().join("NoEnglishNames.glyphs")).unwrap();

        // copyrights: FRA (1st), DEU (2nd), JPN (3rd) => should use FRA
        assert_eq!(
            font.get_default_name("copyrights"),
            Some("Droit d'auteur français")
        );

        // designers: FRA (1st), DEU (2nd) => should use FRA
        assert_eq!(
            font.get_default_name("designers"),
            Some("Concepteur français")
        );

        // manufacturers: ITA (1st), ESP (2nd) => should use ITA
        assert_eq!(
            font.get_default_name("manufacturers"),
            Some("Produttore italiano")
        );

        let localized: Vec<_> = font.localized_names().collect();

        // The FRA copyright should appear in both default and localized
        assert!(localized.contains(&("copyrights", "FRA", "Droit d'auteur français")));
        // The DEU and JPN copyright should only appear in localized
        assert!(localized.contains(&("copyrights", "DEU", "Deutsches Urheberrecht")));
        assert!(localized.contains(&("copyrights", "JPN", "日本の著作権")));
    }

    fn assert_wghtvar_avar_master_and_axes(glyphs_file: &Path) {
        let font = Font::load(glyphs_file).unwrap();
        let wght_idx = font.axes.iter().position(|a| a.tag == "wght").unwrap();
        assert_eq!(
            vec![300.0, 400.0, 700.0],
            font.masters
                .iter()
                .map(|m| m.axes_values[wght_idx].into_inner())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            (400.0, 1),
            (
                font.default_master().axes_values[wght_idx].into_inner(),
                font.default_master_idx
            )
        );
    }

    #[test]
    fn favor_regular_as_origin_glyphs2() {
        assert_wghtvar_avar_master_and_axes(&glyphs2_dir().join("WghtVar_Avar.glyphs"));
    }

    #[test]
    fn favor_regular_as_origin_glyphs3() {
        assert_wghtvar_avar_master_and_axes(&glyphs3_dir().join("WghtVar_Avar.glyphs"));
    }

    #[test]
    fn have_all_the_best_instances() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_Instances.glyphs")).unwrap();
        assert_eq!(
            vec![
                ("Regular", vec![("Weight", 400.0)]),
                ("Bold", vec![("Weight", 700.0)])
            ],
            font.instances
                .iter()
                .map(|inst| (
                    inst.name.as_str(),
                    font.axes
                        .iter()
                        .zip(&inst.axes_values)
                        .map(|(a, v)| (a.name.as_str(), v.0))
                        .collect::<Vec<_>>()
                ))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn read_typo_whatsits() {
        let font = Font::load(&glyphs2_dir().join("WghtVar_OS2.glyphs")).unwrap();
        let master = font.default_master();
        assert_eq!(Some(1193), master.custom_parameters.typo_ascender);
        assert_eq!(Some(-289), master.custom_parameters.typo_descender);
    }

    #[test]
    fn read_os2_flags_default_set() {
        let font = Font::load(&glyphs2_dir().join("WghtVar.glyphs")).unwrap();
        assert_eq!(font.custom_parameters.use_typo_metrics, Some(true));
        assert_eq!(font.custom_parameters.has_wws_names, Some(true));
    }

    #[test]
    fn read_os2_flags_default_unset() {
        let font = Font::load(&glyphs2_dir().join("WghtVar_OS2.glyphs")).unwrap();
        assert_eq!(font.custom_parameters.use_typo_metrics, None);
        assert_eq!(font.custom_parameters.has_wws_names, None);
    }

    #[test]
    fn read_os2_longform_param_names() {
        // Older Glyphs files may use either the short form ("subscriptXSize")
        // or the long UFO form ("openTypeOS2SubscriptXSize").
        let font = Font::load(&glyphs2_dir().join("os2_longform_params.glyphs")).unwrap();
        assert_eq!(font.custom_parameters.strikeout_position, Some(300));
        assert_eq!(font.custom_parameters.strikeout_size, Some(50));
        assert_eq!(font.custom_parameters.subscript_x_offset, Some(-80));
        assert_eq!(font.custom_parameters.subscript_x_size, Some(700));
        assert_eq!(font.custom_parameters.subscript_y_offset, Some(-75));
        assert_eq!(font.custom_parameters.subscript_y_size, Some(650));
        assert_eq!(font.custom_parameters.superscript_x_offset, Some(50));
        assert_eq!(font.custom_parameters.superscript_x_size, Some(600));
        assert_eq!(font.custom_parameters.superscript_y_offset, Some(350));
        assert_eq!(font.custom_parameters.superscript_y_size, Some(600));
    }

    #[test]
    fn read_simple_kerning() {
        let font = Font::load(&glyphs3_dir().join("WghtVar.glyphs")).unwrap();
        assert_eq!(
            HashSet::from(["m01", "E09E0C54-128D-4FEA-B209-1B70BEFE300B",]),
            font.kerning_ltr
                .keys()
                .map(|k| k.as_str())
                .collect::<HashSet<_>>()
        );

        let actual_groups: Vec<_> = font
            .glyphs
            .iter()
            .filter_map(|(name, glyph)| {
                if glyph.left_kern.is_some() || glyph.right_kern.is_some() {
                    Some((
                        name.as_str(),
                        glyph.left_kern.as_deref(),
                        glyph.right_kern.as_deref(),
                    ))
                } else {
                    None
                }
            })
            .collect();

        let actual_kerning = font
            .kerning_ltr
            .get("m01")
            .unwrap()
            .iter()
            .map(|((n1, n2), value)| (n1.as_str(), n2.as_str(), value.0))
            .collect::<Vec<_>>();

        assert_eq!(
            (
                vec![
                    ("bracketleft", Some("bracketleft_L"), Some("bracketleft_R")),
                    (
                        "bracketright",
                        Some("bracketright_L"),
                        Some("bracketright_R")
                    ),
                ],
                vec![
                    ("@MMK_L_bracketleft_R", "exclam", -165.),
                    ("bracketleft", "bracketright", -300.),
                    ("exclam", "@MMK_R_bracketright_L", -160.),
                    ("exclam", "exclam", -360.),
                    ("exclam", "hyphen", 20.),
                    ("hyphen", "hyphen", -150.),
                ],
            ),
            (actual_groups, actual_kerning),
            "{:?}",
            font.kerning_ltr
        );
    }

    #[test]
    fn kern_floats() {
        let font = Font::load(&glyphs3_dir().join("KernFloats.glyphs")).unwrap();

        let kerns = font.kerning_ltr.get("m01").unwrap();
        let key = ("space".to_smolstr(), "space".to_smolstr());
        assert_eq!(kerns.get(&key), Some(&OrderedFloat(4.2001)));
    }

    #[test]
    fn read_simple_anchor() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_Anchors.glyphs")).unwrap();
        assert_eq!(
            vec![
                ("m01", "top", Point::new(300.0, 700.0)),
                ("l2", "top", Point::new(325.0, 725.0))
            ],
            font.glyphs
                .get("A")
                .unwrap()
                .layers
                .iter()
                .flat_map(|l| l.anchors.iter().map(|a| (
                    l.layer_id.as_str(),
                    a.name.as_str(),
                    a.pos
                )))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn read_export_glyph() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_NoExport.glyphs")).unwrap();
        assert_eq!(
            vec![
                ("bracketleft", true),
                ("bracketright", true),
                ("exclam", true),
                ("hyphen", false),
                ("manual-component", true),
                ("space", true),
            ],
            font.glyphs
                .iter()
                .map(|(name, glyph)| (name.as_str(), glyph.export))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn read_fstype_none() {
        let font = Font::load(&glyphs3_dir().join("infinity.glyphs")).unwrap();
        assert!(font.custom_parameters.fs_type.is_none());
    }

    #[test]
    fn read_fstype_zero() {
        let font = Font::load(&glyphs3_dir().join("fstype_0x0000.glyphs")).unwrap();
        assert_eq!(Some(0), font.custom_parameters.fs_type);
    }

    #[test]
    fn short_param_names_take_precedence_in_either_order() {
        let original = std::fs::read_to_string(glyphs3_dir().join("fstype_0x0000.glyphs")).unwrap();
        let placeholder = "{\nname = fsType;\nvalue = (\n);\n}";
        assert!(original.contains(placeholder));
        let short = [
            "{name = fsType; value = ();}",
            "{name = typoAscender; value = 800;}",
            "{name = underlinePosition; value = -100;}",
            "{name = panose; value = (2,0,5,3,0,0,0,0,0,0);}",
        ];
        let long = [
            "{name = openTypeOS2Type; value = (2);}",
            "{name = openTypeOS2TypoAscender; value = 900;}",
            "{name = postscriptUnderlinePosition; value = -200;}",
            "{name = openTypeOS2Panose; value = (2,0,8,3,0,0,0,0,0,0);}",
        ];
        for params in [[short, long].concat(), [long, short].concat()] {
            let source = original.replace(placeholder, &params.join(",\n"));
            let params = Font::load_from_string(&source).unwrap().custom_parameters;
            assert_eq!(params.fs_type, Some(0));
            assert_eq!(params.typo_ascender, Some(800));
            assert_eq!(params.underline_position, Some(OrderedFloat(-100.0)));
            assert_eq!(params.panose, Some(vec![2, 0, 5, 3, 0, 0, 0, 0, 0, 0]));
        }
    }

    #[test]
    fn read_fstype_bits() {
        let font = Font::load(&glyphs3_dir().join("fstype_0x0104.glyphs")).unwrap();
        assert_eq!(Some(0x104), font.custom_parameters.fs_type);
    }

    #[test]
    fn anchor_components() {
        let font = Font::load(&glyphs3_dir().join("ComponentAnchor.glyphs")).unwrap();
        let glyph = font.glyphs.get("A_Aacute").unwrap();
        let acute_comb = glyph.layers[0]
            .shapes
            .iter()
            .find_map(|shape| match shape {
                Shape::Component(c) if c.name == "acutecomb" => Some(c),
                _ => None,
            })
            .unwrap();
        assert_eq!(acute_comb.anchor.as_deref(), Some("top_2"));
    }

    #[test]
    fn parse_alignment_zone_smoke_test() {
        assert_eq!(
            super::parse_alignment_zone("{1, -12}").map(|x| (x.0.0, x.1.0)),
            Some((1., -12.))
        );
        assert_eq!(
            super::parse_alignment_zone("{-5001, 12}").map(|x| (x.0.0, x.1.0)),
            Some((-5001., 12.))
        );
    }

    // a little helper used in tests below
    impl FontMaster {
        fn get_metric(&self, name: &str) -> Option<(f64, f64)> {
            self.metric_values
                .get(name)
                .map(|raw| (raw.pos.0, raw.over.0))
        }
    }

    #[test]
    fn v2_alignment_zones_to_metrics() {
        let font = Font::load(&glyphs2_dir().join("alignment_zones_v2.glyphs")).unwrap();
        let master = font.default_master();

        assert_eq!(master.get_metric("ascender"), Some((800., 17.)));
        assert_eq!(master.get_metric("cap height"), Some((700., 16.)));
        assert_eq!(master.get_metric("baseline"), Some((0., -16.)));
        assert_eq!(master.get_metric("descender"), Some((-200., -17.)));
        assert_eq!(master.get_metric("x-height"), Some((500., 15.)));
        assert_eq!(master.get_metric("italic angle"), None);
    }

    #[test]
    fn v3_duplicate_metrics_first_wins() {
        // In this test font, the default master contains two 'x-height' metric values,
        // the first (501) that applies globally, and a second one (450) that applies
        // only to small-caps, using GSMetric's `filter` attribute which we ignore as
        // it is not relevant to build OS/2 and MVAR tables.
        // We match glyphsLib and only consider the first metric with a given name.
        let font = Font::load(&glyphs3_dir().join("WghtVar_OS2.glyphs")).unwrap();
        let master = font.default_master();

        assert_eq!(master.get_metric("x-height"), Some((501., 0.)));
    }

    #[test]
    fn v2_preserve_custom_alignment_zones() {
        let font = Font::load(&glyphs2_dir().join("alignment_zones_v2.glyphs")).unwrap();
        let master = font.default_master();
        assert_eq!(master.get_metric("zone 1"), Some((1000., 20.)));
        assert_eq!(master.get_metric("zone 2"), Some((-100., -15.)));
    }

    /// glyphsLib reads a Glyphs 3 master's zones off the font metrics *by
    /// index*, so metrics that share a type (an `x-height` with a `filter` and
    /// one without) or have no name at all still own a zone each. Keying them
    /// by name instead cost BadeenDisplay three of its eleven blue zones.
    #[test]
    fn v3_metrics_sharing_a_name_each_keep_a_zone() {
        let font = Font::load(&glyphs3_dir().join("DuplicateMetrics.glyphs")).unwrap();
        let master = font.default_master();

        assert_eq!(
            master
                .alignment_zones()
                .iter()
                .map(|(pos, size)| (pos.into_inner(), size.into_inner()))
                .collect::<Vec<_>>(),
            vec![
                // the baseline zone is (position 0, size -20)
                (0., -20.),
                (300., 20.),
                (300., 20.),
                (600., 20.),
                (600., 20.),
                (700., 20.),
                (800., 20.),
            ]
        );
        // the name-keyed lookups still take the first of a repeated metric
        assert_eq!(master.get_metric("x-height"), Some((300., 20.)));
    }

    /// Blue values are built from the zone list verbatim, so a Glyphs 2
    /// source's duplicate and zero-height zones have to survive parsing.
    /// Folding them into metric overshoots loses both — NotoSerifOttomanSiyaq
    /// states `{0,-20}` three times and fontmake writes all three, and
    /// Homenaje's `{-160, 0}` becomes the `[-160,-160]` pair.
    #[test]
    fn v2_keeps_duplicate_and_zero_height_zones() {
        let font = Font::load(&glyphs2_dir().join("alignment_zones_v2_odd.glyphs")).unwrap();
        assert_eq!(
            font.default_master()
                .alignment_zones()
                .iter()
                .map(|(pos, size)| (pos.into_inner(), size.into_inner()))
                .collect::<Vec<_>>(),
            vec![
                (-634., -15.),
                (-160., 0.),
                (0., -20.),
                (0., -20.),
                (0., -20.),
                (1069., 15.),
            ]
        );
    }

    /// A Glyphs 2 master only writes `baseline` when it isn't zero, so the
    /// baseline metric gets filtered out as unused — and the `{0, -15}` zone
    /// that wanted to attach to it used to be dropped on the floor, costing
    /// NotoSansInscriptionalPahlavi (and much of the Noto corpus) its
    /// `[-15, 0]` blue values. glyphsLib reads a Glyphs 2 master's zones
    /// verbatim and loses none of them.
    #[test]
    fn v2_zone_at_zero_survives_an_implicit_baseline() {
        let font =
            Font::load(&glyphs2_dir().join("alignment_zones_v2_implicit_baseline.glyphs")).unwrap();
        let master = font.default_master();

        assert_eq!(
            master
                .alignment_zones()
                .iter()
                .copied()
                .map(|(pos, size)| (pos.into_inner(), size.into_inner()))
                .collect::<Vec<_>>(),
            vec![
                (-352., -15.),
                (0., -15.),
                (536., 15.),
                (760., 15.),
                (1069., 15.),
            ]
        );
    }

    /// A Glyphs 3 metric the designer added has a name and no type. Keying
    /// metrics on the type alone put every one of them under the empty string,
    /// so all but the first were dropped along with their alignment zones —
    /// which is how NotoSerifDivesAkuru lost four of its ten blue zones.
    #[test]
    fn v3_custom_named_metrics_are_distinct() {
        let font = Font::load(&glyphs3_dir().join("PsHints.glyphs")).unwrap();
        let master = font.default_master();

        assert_eq!(master.get_metric("custom high"), Some((620., 14.)));
        assert_eq!(master.get_metric("custom low"), Some((-300., -20.)));
        // the typed metrics still key on their type
        assert_eq!(master.get_metric("ascender"), Some((800., 16.)));

        assert_eq!(
            master
                .alignment_zones()
                .iter()
                .copied()
                .map(|(pos, size)| (pos.into_inner(), size.into_inner()))
                .collect::<Vec<_>>(),
            vec![
                (-300., -20.),
                (-200., -17.),
                (0., -18.),
                (500., 12.),
                (620., 14.),
                (800., 16.),
            ]
        );
    }

    // If the source explicitly sets a category we don't recognize, we keep it unset
    // rather than letting the name-based GlyphData guess override the author's intent.
    // https://github.com/googlefonts/fontc/issues/2055
    #[test]
    fn unknown_glyph_category() {
        let raw = super::RawGlyph {
            glyphname: "A".into(),
            category: Some("Fake".into()),
            ..Default::default()
        };

        let cooked = raw
            .build(FormatVersion::V2, &GlyphData::default(), &[])
            .unwrap();
        assert_eq!((cooked.category, cooked.sub_category), (None, None));
    }

    // FEA glyph predicates compare what the source stored, so `source_info` keeps the raw
    // strings even where cooking dropped (an unknown category) or invented (a GlyphData
    // fallback) a value. `case` has no cooked counterpart at all.
    #[test]
    fn source_info_is_what_the_source_said() {
        let raw = super::RawGlyph {
            glyphname: "A".into(),
            category: Some("Fake".into()),
            case: Some("upper".into()),
            ..Default::default()
        };

        let cooked = raw
            .build(FormatVersion::V2, &GlyphData::default(), &[])
            .unwrap();
        assert_eq!(cooked.category, None, "'Fake' is not a category we know");
        assert_eq!(
            cooked.source_info,
            SourceGlyphInfo {
                category: Some("Fake".into()),
                sub_category: None,
                case: Some("upper".into()),
            }
        );

        // a glyph the source said nothing about says nothing here either, even
        // when GlyphData fills the cooked category in
        let raw = super::RawGlyph {
            glyphname: "A".into(),
            ..Default::default()
        };
        let cooked = raw
            .build(FormatVersion::V2, &GlyphData::default(), &[])
            .unwrap();
        assert_eq!(cooked.category, Some(Category::Letter));
        assert_eq!(cooked.source_info, SourceGlyphInfo::default());
    }

    // An unrecognized *explicit* subCategory on an underscore-named glyph must not fall
    // through to the name-based Ligature guess: the author set something, so we leave the
    // slot None (which later resolves to Base from anchors) instead of guessing Ligature.
    // https://github.com/googlefonts/fontc/issues/2055
    #[test]
    fn explicit_unknown_subcategory_does_not_revert_to_ligature_guess() {
        let raw = super::RawGlyph {
            glyphname: "a_a".into(),
            category: Some("Letter".into()),
            sub_category: Some("Conjunct-but-fontc-doesnt-know-it".into()),
            ..Default::default()
        };

        let cooked = raw
            .build(FormatVersion::V2, &GlyphData::default(), &[])
            .unwrap();
        assert_eq!(cooked.category, Some(Category::Letter));
        assert_eq!(cooked.sub_category, None); // NOT Some(Ligature)
    }

    #[test]
    fn gasp_table_either_case() {
        // Glyphs writes this parameter with either case and the uppercase
        // spelling is the more common one in the wild, but we only matched
        // the lowercase one, so the table was silently dropped.
        let expected = BTreeMap::from([(8, 10), (20, 7), (65535, 15), (65536, 1)]);
        for file in ["WghtVarGasp.glyphs", "WghtVarGaspUppercase.glyphs"] {
            let font = Font::load(&glyphs3_dir().join(file)).unwrap();
            assert_eq!(
                Some(&expected),
                font.custom_parameters.gasp_table.as_ref(),
                "{file}"
            );
        }
    }

    #[test]
    fn custom_params_disable() {
        let font = Font::load(&glyphs3_dir().join("custom_param_disable.glyphs")).unwrap();

        assert!(font.custom_parameters.fs_type.is_none())
    }

    #[test]
    fn parse_numbers() {
        let font = Font::load(&glyphs3_dir().join("number_value.glyphs")).unwrap();
        assert_eq!(
            font.masters[0].number_values.get("foo"),
            Some(&OrderedFloat(12.4f64))
        );
        assert_eq!(
            font.masters[1].number_values.get("foo"),
            Some(&OrderedFloat(0f64))
        );
    }

    #[test]
    fn read_font_metrics() {
        let font =
            Font::load(&glyphs3_dir().join("GlobalMetrics_font_customParameters.glyphs")).unwrap();
        assert_eq!(Some(950), font.custom_parameters.typo_ascender);
        assert_eq!(Some(-350), font.custom_parameters.typo_descender);
        assert_eq!(Some(0), font.custom_parameters.typo_line_gap);
        assert_eq!(Some(950), font.custom_parameters.hhea_ascender);
        assert_eq!(Some(-350), font.custom_parameters.hhea_descender);
        assert_eq!(Some(0), font.custom_parameters.hhea_line_gap);
        assert_eq!(Some(1185), font.custom_parameters.win_ascent);
        assert_eq!(Some(420), font.custom_parameters.win_descent);
        assert_eq!(
            Some(OrderedFloat(42_f64)),
            font.custom_parameters.underline_thickness
        );
        assert_eq!(
            Some(OrderedFloat(-300_f64)),
            font.custom_parameters.underline_position
        );
    }

    #[test]
    fn read_longform_metric_param_names() {
        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
fontMaster = (
{
customParameters = (
{name = postscriptUnderlineThickness; value = 70;},
{name = postscriptUnderlinePosition; value = -120;},
{name = openTypeOS2TypoAscender; value = 800;},
{name = openTypeOS2TypoDescender; value = -200;},
{name = openTypeOS2TypoLineGap; value = 10;},
{name = openTypeOS2WinAscent; value = 1000;},
{name = openTypeOS2WinDescent; value = 300;},
{name = openTypeHheaAscender; value = 900;},
{name = openTypeHheaDescender; value = -250;},
{name = openTypeHheaLineGap; value = 20;},
{name = openTypeVheaVertTypoAscender; value = 500;},
{name = openTypeVheaVertTypoDescender; value = -500;},
{name = openTypeVheaVertTypoLineGap; value = 30;}
);
id = "m01";
},
{
customParameters = (
{name = vheaVertTypoAscender; value = 510;},
{name = vheaVertTypoDescender; value = -510;},
{name = vheaVertTypoLineGap; value = 40;}
);
id = "m02";
}
);
unitsPerEm = 1000;
}"#,
        )
        .unwrap();
        let params = &font.masters[0].custom_parameters;
        assert_eq!(params.underline_thickness, Some(OrderedFloat(70.0)));
        assert_eq!(params.underline_position, Some(OrderedFloat(-120.0)));
        assert_eq!(params.typo_ascender, Some(800));
        assert_eq!(params.typo_descender, Some(-200));
        assert_eq!(params.typo_line_gap, Some(10));
        assert_eq!(params.win_ascent, Some(1000));
        assert_eq!(params.win_descent, Some(300));
        assert_eq!(params.hhea_ascender, Some(900));
        assert_eq!(params.hhea_descender, Some(-250));
        assert_eq!(params.hhea_line_gap, Some(20));
        assert_eq!(params.vhea_ascender, Some(500));
        assert_eq!(params.vhea_descender, Some(-500));
        assert_eq!(params.vhea_line_gap, Some(30));

        let params = &font.masters[1].custom_parameters;
        assert_eq!(params.vhea_ascender, Some(510));
        assert_eq!(params.vhea_descender, Some(-510));
        assert_eq!(params.vhea_line_gap, Some(40));
    }

    #[test]
    fn parse_legacy_stylistic_set_name() {
        let font = Font::load(&glyphs2_dir().join("FeaLegacyName.glyphs")).unwrap();
        assert_eq!(font.features.len(), 2);
        let [ss01, ss02] = font.features.as_slice() else {
            panic!("wrong number of features");
        };

        assert!(
            ss01.content
                .contains("name 3 1 0x409 \"Alternate placeholder\"")
        );
        assert!(!ss02.content.contains("name 3 1"))
    }

    // <https://github.com/googlefonts/fontc/issues/1175>
    #[test]
    fn one_italic_is_enough() {
        let font = Font::load(&glyphs2_dir().join("ItalicItalic.glyphs")).unwrap();
        for master in font.masters {
            let mut fragments = master.name.split_ascii_whitespace().collect::<Vec<_>>();
            fragments.sort();
            for words in fragments.windows(2) {
                assert!(
                    words[0] != words[1],
                    "Multiple instances of {} in {}",
                    words[0],
                    master.name
                );
            }
        }
    }

    #[test]
    fn master_name_contains_italic() {
        // ensure that we don't add 'Italic' to a name like 'ThinItalic' (that contains
        // the word italic, but not as a standalone word)

        let font = Font::load(&glyphs2_dir().join("MasterNameNotExactlyItalic.glyphs")).unwrap();

        assert_eq!(font.default_master().name, "ThinItalic");
    }

    /// A Glyphs 2 master's name is built from three whole components, not
    /// from the words in them: `custom = "Regular Italic"` names a master
    /// "Regular Italic". Only a component that is exactly "Regular" is
    /// redundant, and only while something else is left to name the master.
    ///
    /// Every expectation here is what glyphsLib 6.13.1's `GSFontMaster.name`
    /// returns for the same (width, weight, custom, italicAngle).
    /// <https://github.com/googlefonts/glyphsLib/blob/6.13.1/Lib/glyphsLib/classes.py#L1714-L1725>
    #[rstest]
    #[case::nothing_at_all(None, None, None, None, "Regular")]
    #[case::weight_only(None, Some("Bold"), None, None, "Bold")]
    #[case::width_only(Some("Condensed"), None, None, None, "Condensed")]
    #[case::width_and_weight(Some("Condensed"), Some("Bold"), None, None, "Condensed Bold")]
    // a custom that is exactly "Regular" is redundant like the others...
    #[case::custom_is_regular(None, None, Some("Regular"), None, "Regular")]
    #[case::regular_among_three(
        Some("Condensed"),
        Some("Bold"),
        Some("Regular"),
        None,
        "Condensed Bold"
    )]
    // ...but "Regular" inside a multi-word custom is part of the name.
    // Fahkwang and Bai Jamjuree, both by cadsondemak, name their italic
    // Regular master this way.
    #[case::regular_italic(None, None, Some("Regular Italic"), Some(10.0), "Regular Italic")]
    #[case::regular_lowercase_italic(
        None,
        None,
        Some("Regular italic"),
        Some(10.0),
        // lowercase "italic" isn't the word glyphsLib looks for
        "Regular italic Italic"
    )]
    #[case::regular_bold(
        Some("Regular"),
        Some("Regular"),
        Some("Regular Bold"),
        None,
        "Regular Bold"
    )]
    #[case::regular_oblique(None, None, Some("Regular Oblique"), Some(12.0), "Regular Oblique")]
    // the italic angle names the master when nothing else does...
    #[case::italic_angle_only(None, None, None, Some(10.0), "Italic")]
    #[case::bold_italic(None, Some("Bold"), None, Some(10.0), "Bold Italic")]
    #[case::light_extra_italic(
        None,
        Some("Light"),
        Some("Extra italic"),
        Some(10.0),
        "Light Extra italic Italic"
    )]
    // ...but never twice: https://github.com/googlefonts/fontc/issues/1175
    #[case::already_italic(None, None, Some("Thin Italic"), Some(10.0), "Thin Italic")]
    #[case::italic_not_a_word(None, None, Some("ThinItalic"), Some(10.0), "ThinItalic")]
    #[case::already_oblique(None, None, Some("Oblique"), Some(12.0), "Oblique")]
    #[case::bold_oblique(None, Some("Bold"), Some("Oblique"), Some(12.0), "Bold Oblique")]
    // a zero italic angle is no italic angle
    #[case::upright_zero_angle(None, Some("Bold"), None, Some(0.0), "Bold")]
    fn v2_master_name(
        #[case] width: Option<&str>,
        #[case] weight: Option<&str>,
        #[case] custom: Option<&str>,
        #[case] italic_angle: Option<f64>,
        #[case] expected: &str,
    ) {
        // by the time masters are named, v2_to_v3 has moved the italic angle
        // into the metrics
        let mut font = RawFont {
            metrics: vec![RawMetric {
                type_: "italic angle".into(),
                ..Default::default()
            }],
            font_master: vec![RawFontMaster {
                id: "m01".into(),
                width: width.map(String::from),
                weight: weight.map(String::from),
                custom: custom.map(String::from),
                metric_values: vec![RawMetricValue {
                    pos: italic_angle.map(OrderedFloat),
                    over: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        font.default_master_names();

        assert_eq!(font.font_master[0].name.as_deref(), Some(expected));
    }

    /// A name the source spells out is used as is, never rebuilt.
    #[test]
    fn v2_master_name_from_the_source_wins() {
        let mut font = RawFont {
            font_master: vec![RawFontMaster {
                id: "m01".into(),
                name: Some("Whatever The Designer Said".into()),
                weight: Some("Bold".into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        font.default_master_names();

        assert_eq!(
            font.font_master[0].name.as_deref(),
            Some("Whatever The Designer Said")
        );
    }

    // We had a bug where if a master wasn't at a mapping point the Axis Mapping was modified
    #[test]
    fn ignore_masters_if_axis_mapping() {
        let font = Font::load(&glyphs2_dir().join("MasterNotMapped.glyphs")).unwrap();
        let mapping = &font.axis_mappings.0.get("Weight").unwrap().0;
        assert_eq!(
            vec![
                (OrderedFloat(400_f64), OrderedFloat(40.0)),
                (OrderedFloat(700_f64), OrderedFloat(70.0))
            ],
            *mapping
        );
    }

    #[rstest]
    #[case::rotate_0(0.0, Affine::new([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]))]
    #[case::rotate_360(360.0, Affine::new([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]))]
    #[case::rotate_90(90.0, Affine::new([0.0, 1.0, -1.0, 0.0, 0.0, 0.0]))]
    #[case::rotate_minus_90(-90.0, Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, 0.0]))]
    #[case::rotate_180(180.0, Affine::new([-1.0, 0.0, 0.0, -1.0, 0.0, 0.0]))]
    #[case::rotate_minus_180(-180.0, Affine::new([-1.0, 0.0, 0.0, -1.0, 0.0, 0.0]))]
    #[case::rotate_270(270.0, Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, 0.0]))]
    #[case::rotate_minus_270(-270.0, Affine::new([0.0, 1.0, -1.0, 0.0, 0.0, 0.0]))]
    #[case::rotate_450(450.0, Affine::new([0.0, 1.0, -1.0, 0.0, 0.0, 0.0]))]
    #[case::rotate_540(540.0, Affine::new([-1.0, 0.0, 0.0, -1.0, 0.0, 0.0]))]
    fn cardinal_rotation_contain_exact_zeros_and_ones(
        #[case] angle: f64,
        #[case] expected: Affine,
    ) {
        // When Glyphs 3 components are rotated by a 90, 180 or 270 degree angle,
        // we want to match fontTools Transform.rotate() and have the sine and
        // cosine terms rounded exactly to 0.0 or ±1.0 to avoid unnecessary diffs
        // upon rounding transformed coordinates to integer:
        // https://github.com/googlefonts/fontc/issues/1218
        assert_eq!(expected, normalized_rotation(angle));
    }

    #[rstest]
    #[case::rotate_30(30.0, 4, Affine::new([0.866, 0.5, -0.5, 0.866, 0.0, 0.0]))]
    #[case::rotate_minus_30(-30.0, 4, Affine::new([0.866, -0.5, 0.5, 0.866, 0.0, 0.0]))]
    #[case::rotate_almost_90(
        90.01, 8, Affine::new([-0.00017453, 0.99999998, -0.99999998, -0.00017453, 0.0, 0.0])
    )]
    fn non_cardinal_rotation_left_untouched(
        #[case] angle: f64,
        #[case] precision: u8,
        #[case] expected: Affine,
    ) {
        // any other angles' sin and cos != (0, ±1) are passed through unchanged
        assert_eq!(expected, round(normalized_rotation(angle), precision));
    }

    #[test]
    fn parse_colrv1_identify_colr_glyphs() {
        let font = Font::load(&glyphs3_dir().join("COLRv1-gradient.glyphs")).unwrap();
        let expected_colr = HashSet::from(["A", "B", "C", "D", "K", "L", "M", "N"]);
        assert_eq!(
            expected_colr,
            font.glyphs
                .values()
                .filter(|g| g.layers.iter().all(|l| l.attributes.color))
                .map(|g| g.name.as_str())
                .collect::<HashSet<_>>()
        );
    }

    #[test]
    fn parse_colrv1_gradients() {
        let font = Font::load(&glyphs3_dir().join("COLRv1-gradient.glyphs")).unwrap();
        let expected_colr = HashSet::from([
            (
                "A",
                Gradient {
                    start: vec![OrderedFloat(0.1), OrderedFloat(0.1)],
                    end: vec![OrderedFloat(0.9), OrderedFloat(0.9)],
                    colors: vec![
                        ColorStop {
                            color: Color::rgba(255, 0, 0, 255),
                            stop_offset: 0.into(),
                        },
                        ColorStop {
                            color: Color::rgba(0, 0, 255, 255),
                            stop_offset: 1.into(),
                        },
                    ],
                    ..Default::default()
                },
            ),
            (
                "N",
                Gradient {
                    start: vec![OrderedFloat(1.0), OrderedFloat(1.0)],
                    end: vec![OrderedFloat(0.0), OrderedFloat(0.0)],
                    colors: vec![
                        ColorStop {
                            color: Color::rgba(255, 0, 0, 255),
                            stop_offset: 0.into(),
                        },
                        ColorStop {
                            color: Color::rgba(0, 0, 255, 255),
                            stop_offset: 1.into(),
                        },
                    ],
                    style: "circle".to_string(),
                    ..Default::default()
                },
            ),
        ]);
        assert_eq!(
            expected_colr,
            font.glyphs
                .values()
                .filter(|g| expected_colr.iter().any(|(name, _)| *name == g.name))
                .flat_map(|g| g.layers.iter().flat_map(|l| l.shapes.iter()).map(|s| (
                    g.name.as_str(),
                    s.attributes().gradient.as_ref().unwrap().clone()
                )))
                .collect::<HashSet<_>>()
        );
    }

    #[test]
    fn parse_grayscale_colors() {
        let font = Font::load(&glyphs3_dir().join("COLRv1-grayscale.glyphs")).unwrap();
        assert_eq!(
            vec![
                ColorStop {
                    color: Color::rgba(64, 64, 64, 255),
                    stop_offset: 0.into(),
                },
                ColorStop {
                    color: Color::rgba(0, 0, 0, 255),
                    stop_offset: 1.into(),
                },
            ],
            font.glyphs
                .values()
                .flat_map(
                    |g| g.layers.iter().flat_map(|l| l.shapes.iter()).flat_map(|s| s
                        .attributes()
                        .gradient
                        .iter()
                        .flat_map(|g| g.colors.iter())
                        .cloned())
                )
                .collect::<Vec<_>>()
        );
    }

    // we want to match glyphsLib and use a value of 600 if the width is missing.
    #[test]
    fn missing_width_no_problem() {
        let font = Font::load(&glyphs3_dir().join("MissingWidth.glyphs")).unwrap();
        let glyph = font.glyphs.get("widthless").unwrap();
        assert_eq!(glyph.layers[0].width, 600.);
    }

    #[test]
    fn read_preferred_names_from_properties() {
        let font = Font::load(&glyphs3_dir().join("PreferableNames.glyphs")).unwrap();
        assert_eq!(
            vec![
                Some("Pref Family Name"),
                Some("Pref Regular"),
                Some("Name 25?!")
            ],
            vec![
                font.get_default_name("preferredFamilyNames"),
                font.get_default_name("preferredSubfamilyNames"),
                font.get_default_name("variationsPostScriptNamePrefix"),
            ]
        );
    }

    #[test]
    fn zero_value_metrics() {
        let font = Font::load(&glyphs3_dir().join("ZeroMetrics.glyphs")).unwrap();
        let master = font.default_master();
        assert_eq!(master.ascender(), Some(789.));
        // this has no value set, but has overshoot set, so this should be a 0
        assert_eq!(master.cap_height(), Some(0.));
        // this has neither value nor overshoot, but since the metric is defined,
        // it's still here and still zero
        assert_eq!(master.x_height(), Some(0.));
        // but this metric is not defined in the font, so it it's `None`
        assert_eq!(master.italic_angle(), None);
    }

    /// If there is a variable instance and it does not have a set familyName,
    /// we should still use names stored in that instance.
    #[test]
    fn names_from_instances() {
        let font = Font::load(&glyphs3_dir().join("InstanceNames.glyphs")).unwrap();
        assert_eq!(
            font.get_default_name("preferredSubfamilyNames").unwrap(),
            "Italic"
        )
    }

    #[rstest]
    #[case::v2(glyphs2_dir())]
    #[case::v3(glyphs3_dir())]
    fn glyph_production_names(#[case] glyphs_dir: PathBuf) {
        let font = Font::load(&glyphs_dir.join("ProductionNames.glyphs")).unwrap();
        let glyphs = font.glyphs;

        // this glyph has no production name in GlyphData.xml nor in the .glyphs file
        assert_eq!(glyphs.get("A").unwrap().production_name, None);

        // this one would have 'dotlessi' in GlyphData.xml, but the .glyphs file overrides it
        assert_eq!(
            glyphs.get("idotless").unwrap().production_name,
            Some("uni0131".into())
        );

        // this has no custom production_name in the .glyphs file, and the one from
        // GlyphData.xml is used
        assert_eq!(
            glyphs.get("nbspace").unwrap().production_name,
            Some("uni00A0".into())
        );
    }

    #[test]
    fn parse_axis_rules() {
        let raw = RawFont::load(&glyphs3_dir().join("AxisRules.glyphs")).unwrap();
        let space = &raw.glyphs[0];
        let axes = &space.layers[0].attributes.axis_rules;
        assert_eq!(
            axes,
            &[
                AxisRule {
                    min: None,
                    max: Some(OrderedFloat(400.0))
                },
                AxisRule {
                    min: Some(OrderedFloat(100.0)),
                    max: None,
                },
                AxisRule {
                    min: None,
                    max: None,
                },
            ]
        )
    }

    #[test]
    fn parse_fractional_axis_rules() {
        let plist =
            r#"{ axisRules = ({ min = 39.6; max = 39.99; }, { min = 20; max = "60.5"; }); }"#;
        let attrs = LayerAttributes::parse_plist(plist).unwrap();
        assert_eq!(
            attrs.axis_rules,
            [
                AxisRule {
                    min: Some(OrderedFloat(39.6)),
                    max: Some(OrderedFloat(39.99)),
                },
                AxisRule {
                    min: Some(OrderedFloat(20.0)),
                    max: Some(OrderedFloat(60.5)),
                },
            ]
        )
    }

    #[test]
    fn drop_axis_rules_if_no_assoc_master() {
        // as in, if it's a bracket layer it doesn't need axis rules
        let font = Font::load(&glyphs3_dir().join("AxisRules.glyphs")).unwrap();
        let space = font.glyphs.get("space").unwrap();
        assert!(space.layers[0].attributes.axis_rules.is_empty());
    }

    #[test]
    fn parse_v2_bracket_layers() {
        let font = Font::load(&glyphs2_dir().join("AxisRules.glyphs")).unwrap();
        let glyph = font.glyphs.get("space").unwrap();
        assert_eq!(
            glyph.bracket_layers[0].attributes.axis_rules,
            [
                AxisRule {
                    min: None,
                    max: Some(OrderedFloat(141.0))
                },
                AxisRule::default()
            ]
        );
    }

    #[test]
    fn parse_layer_normal() {
        for name in &["[60]", "Light Extended [ 60 ]"] {
            let rule = AxisRule::from_layer_name(name);
            assert_eq!(
                rule,
                Some(AxisRule {
                    min: Some(OrderedFloat(60.0)),
                    max: None
                }),
                "{name}"
            )
        }
    }

    #[test]
    fn parse_layer_reversed() {
        for name in &["]60]", "Light Extended ] 60 ]"] {
            let rule = AxisRule::from_layer_name(name);
            assert_eq!(
                rule,
                Some(AxisRule {
                    min: None,
                    max: Some(OrderedFloat(60.0))
                })
            )
        }
    }

    #[test]
    fn parse_layer_fails() {
        for name in &["[hi]", "[45opsz]", "Medium [499‹wg]", "[39.6]"] {
            assert!(AxisRule::from_layer_name(name).is_none(), "{name}")
        }
    }

    #[test]
    fn v2_bracket_layers() {
        let font = Font::load(&glyphs2_dir().join("WorkSans-minimal-bracketlayer.glyphs")).unwrap();
        let glyph = font.glyphs.get("colonsign").unwrap();
        assert_eq!(glyph.layers.len(), 3);
        assert_eq!(glyph.bracket_layers.len(), 3);

        assert!(
            glyph
                .layers
                .iter()
                .all(|l| l.attributes.axis_rules.is_empty())
        );
        assert!(
            glyph
                .bracket_layers
                .iter()
                .all(|l| !l.attributes.axis_rules.is_empty())
        );
    }

    fn raw_layer(
        layer_id: &str,
        master_id: Option<&str>,
        rules: &[(Option<f64>, Option<f64>)],
    ) -> RawLayer {
        RawLayer {
            name: format!("name-{layer_id}"),
            layer_id: layer_id.into(),
            associated_master_id: master_id.map(Into::into),
            attributes: LayerAttributes {
                axis_rules: rules
                    .iter()
                    .map(|(min, max)| AxisRule {
                        min: min.map(OrderedFloat),
                        max: max.map(OrderedFloat),
                    })
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn layer_summary(layers: &[RawLayer]) -> Vec<(&str, Option<&str>, &str, usize)> {
        layers
            .iter()
            .map(|l| {
                (
                    l.layer_id.as_str(),
                    l.associated_master_id.as_deref(),
                    l.name.as_str(),
                    l.attributes.axis_rules.len(),
                )
            })
            .collect()
    }

    // Widths as Glyphs 3.5 exports them: both ends of a rule are inclusive, and
    // of several alternate layers that apply, the last one wins.
    #[rstest]
    #[case(300.0, [601, 500, 500, 607])]
    #[case(400.0, [602, 604, 605, 607])]
    #[case(500.0, [602, 604, 605, 500])]
    fn apply_alternate_layers(#[case] wght: f64, #[case] expected: [i32; 4]) {
        let mut font = Font::load_from_string(
            r#"{
.formatVersion = 3;
axes = ({ name = Weight; tag = wght; });
fontMaster = ({ id = m01; axesValues = (400); });
glyphs = (
{ glyphname = a; layers = (
{ layerId = m01; width = 500; },
{ associatedMasterId = m01; attr = { axisRules = ({ min = 300; max = 400; }); }; layerId = a1; width = 601; },
{ associatedMasterId = m01; attr = { axisRules = ({ min = 400; }); }; layerId = a2; width = 602; }
); },
{ glyphname = b; layers = (
{ layerId = m01; width = 500; },
{ associatedMasterId = m01; attr = { axisRules = ({ min = 350; }); }; layerId = b1; width = 603; },
{ associatedMasterId = m01; attr = { axisRules = ({ min = 380; }); }; layerId = b2; width = 604; }
); },
{ glyphname = c; layers = (
{ layerId = m01; width = 500; },
{ associatedMasterId = m01; attr = { axisRules = ({ min = 380; }); }; layerId = c2; width = 606; },
{ associatedMasterId = m01; attr = { axisRules = ({ min = 350; }); }; layerId = c1; width = 605; }
); },
{ glyphname = d; layers = (
{ layerId = m01; width = 500; },
{ associatedMasterId = m01; attr = { axisRules = ({ max = 400; }); }; layerId = d1; width = 607; }
); }
);
unitsPerEm = 1000;
}"#,
        )
        .unwrap();
        font.apply_alternate_layers(&[wght.into()]);
        for (name, width) in ["a", "b", "c", "d"].into_iter().zip(expected) {
            let glyph = &font.glyphs[name];
            assert!(glyph.bracket_layers.is_empty(), "{name}");
            assert_eq!(glyph.layers.len(), 1, "{name}");
            assert_eq!(glyph.layers[0].layer_id, "m01", "{name}");
            assert_eq!(glyph.layers[0].width, width as f64, "{name} at {wght}");
        }
    }

    #[test]
    fn resolve_reverse_bracket_layers_swap_in_every_master() {
        let min_100 = [(Some(100.0), None)];
        let blank = [(None, None)];
        let mut layers = vec![
            raw_layer("M1", None, &min_100),
            raw_layer("B1", Some("M1"), &blank),
            raw_layer("X1", Some("M1"), &[(None, Some(50.0))]),
            raw_layer("M2", None, &min_100),
            raw_layer("B2", Some("M2"), &blank),
        ];
        resolve_reverse_bracket_layers(&mut layers);
        assert_eq!(
            layer_summary(&layers),
            [
                ("M1", None, "name-B1", 0),
                ("B1", Some("M1"), "name-M1", 1),
                ("X1", Some("M1"), "name-X1", 1),
                ("M2", None, "name-B2", 0),
                ("B2", Some("M2"), "name-M2", 1),
            ]
        );
        assert_eq!(
            layers[1].attributes.axis_rules[0].min,
            Some(OrderedFloat(100.0))
        );
    }

    #[test]
    fn resolve_reverse_bracket_layers_swap_multiple_axes() {
        let mut layers = vec![
            raw_layer("M1", None, &[(Some(100.0), None), (None, None)]),
            raw_layer("B1", Some("M1"), &[(None, None), (None, None)]),
        ];
        resolve_reverse_bracket_layers(&mut layers);
        assert_eq!(
            layer_summary(&layers),
            [("M1", None, "name-B1", 0), ("B1", Some("M1"), "name-M1", 2)]
        );
    }

    #[test]
    fn resolve_reverse_bracket_layers_ignore() {
        let min_100 = [(Some(100.0), None)];
        let blank = [(None, None)];
        for (mut layers, ignored) in [
            // master without axis rules
            (
                vec![
                    raw_layer("M1", None, &[]),
                    raw_layer("B1", Some("M1"), &blank),
                ],
                vec!["B1"],
            ),
            // master with blank axis rules, blank alternate stored first
            (
                vec![
                    raw_layer("B1", Some("M1"), &blank),
                    raw_layer("M1", None, &blank),
                ],
                vec!["B1"],
            ),
            // bounded master with more than one blank alternate
            (
                vec![
                    raw_layer("M1", None, &min_100),
                    raw_layer("B1", Some("M1"), &blank),
                    raw_layer("B2", Some("M1"), &blank),
                    raw_layer("X1", Some("M1"), &[(None, Some(50.0))]),
                ],
                vec!["B1", "B2"],
            ),
        ] {
            let before = layers.clone();
            resolve_reverse_bracket_layers(&mut layers);
            // the ignored layers lose their axis rules, and are then skipped
            // as drafts; nothing else changes
            for (layer, old) in layers.iter().zip(&before) {
                assert_eq!(layer.layer_id, old.layer_id);
                if ignored.contains(&layer.layer_id.as_str()) {
                    assert!(layer.attributes.axis_rules.is_empty());
                    assert!(layer.is_draft());
                } else {
                    assert_eq!(layer, old);
                }
            }
        }
    }

    #[test]
    fn is_blank_alternate() {
        let blank = [(None, None)];
        assert!(raw_layer("B1", Some("M1"), &blank).is_blank_alternate());
        assert!(raw_layer("B1", Some("M1"), &[(None, None), (None, None)]).is_blank_alternate());

        let mut brace = raw_layer("B1", Some("M1"), &blank);
        brace.attributes.coordinates = vec![OrderedFloat(75.0)];
        let mut color = raw_layer("B1", Some("M1"), &blank);
        color.attributes.color = true;
        let mut smart = raw_layer("B1", Some("M1"), &blank);
        smart.part_selection.insert("Width".into(), 2);
        for (layer, why) in [
            (raw_layer("M1", None, &blank), "master"),
            (raw_layer("M1", Some("M1"), &blank), "master with own id"),
            (raw_layer("B1", Some("M1"), &[]), "no axis rules"),
            (raw_layer("B1", Some("M1"), &[(Some(100.0), None)]), "min"),
            (raw_layer("B1", Some("M1"), &[(None, Some(50.0))]), "max"),
            (
                raw_layer("B1", Some("M1"), &[(None, None), (Some(1.0), None)]),
                "bounded second axis",
            ),
            (brace, "brace"),
            (color, "color"),
            (smart, "smart component"),
        ] {
            assert!(!layer.is_blank_alternate(), "{why}");
        }
    }

    #[test]
    fn resolve_reverse_bracket_layers_not_applicable() {
        let min_100 = [(Some(100.0), None)];
        let mut brace = raw_layer("B1", Some("M1"), &[(None, None)]);
        brace.attributes.coordinates = vec![OrderedFloat(75.0)];
        for mut layers in [
            // bounded master without a blank alternate
            vec![
                raw_layer("M1", None, &min_100),
                raw_layer("X1", Some("M1"), &[(None, Some(50.0))]),
            ],
            // bounded master with a plain backup layer (no axis rules)
            vec![
                raw_layer("M1", None, &min_100),
                raw_layer("X1", Some("M1"), &[]),
            ],
            // the blank alternate is also a brace layer
            vec![raw_layer("M1", None, &min_100), brace.clone()],
        ] {
            let before = layers.clone();
            resolve_reverse_bracket_layers(&mut layers);
            assert_eq!(layers, before);
        }
    }

    #[test]
    fn v3_bracket_layers() {
        let font = Font::load(&glyphs3_dir().join("LibreFranklin-bracketlayer.glyphs")).unwrap();
        let glyph = font.glyphs.get("peso").unwrap();
        assert_eq!(glyph.layers.len(), 2);
        assert_eq!(glyph.bracket_layers.len(), 2);

        assert!(
            glyph
                .layers
                .iter()
                .all(|l| l.attributes.axis_rules.is_empty())
        );
        assert!(
            glyph
                .bracket_layers
                .iter()
                .all(|l| !l.attributes.axis_rules.is_empty())
        );
    }

    #[test]
    fn reads_version_defaults_and_explicit_zero() {
        for (version, major, minor) in [
            ("", 1, 0),
            ("versionMajor = 0;", 0, 0),
            ("versionMajor = 2; versionMinor = 15;", 2, 15),
        ] {
            let source = format!(
                "{{ .formatVersion = 3; fontMaster = ({{ id = m01; }}); unitsPerEm = 1000; {version} }}"
            );
            let font = Font::load_from_string(&source).unwrap();
            assert_eq!((font.version_major, font.version_minor), (major, minor));
        }
    }

    #[test]
    fn reads_instance_export_metadata() {
        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
fontMaster = ({ id = m01; });
unitsPerEm = 1000;
instances = (
{ name = Regular; },
{ name = Bold; weightClass = 700; widthClass = 3; linkStyle = Book;
customParameters = (
{ name = vendorID; value = IGNR; disabled = 1; },
{ name = vendorID; value = EXPO; }
);
properties = ({ key = preferredFamilyNames; values = ({ language = dflt; value = Preferred; }); });
}
);
}"#,
        )
        .unwrap();
        let absent = &font.instances[0];
        assert_eq!(absent.weight_class, None);
        assert_eq!(absent.width_class, None);
        let export = &font.instances[1];
        assert_eq!(export.weight_class, Some(700));
        assert_eq!(export.width_class, Some(3));
        assert_eq!(export.custom_parameters.vendor_id.as_deref(), Some("EXPO"));
        assert_eq!(export.link_style.as_deref(), Some("Book"));
        assert!(!export.is_bold);
        assert_eq!(
            export.get_default_name("preferredFamilyNames"),
            Some("Preferred")
        );
    }

    #[test]
    fn glyphs2_instance_naming_parameters_become_properties() {
        // Glyphs 3 turns these Glyphs 2 parameters into properties on opening
        // the file; the vendor and version parameters stay live in both.
        let font = Font::load_from_string(
            r#"{
familyName = Example;
fontMaster = ({ id = m01; });
unitsPerEm = 1000;
instances = ({ name = Regular; customParameters = (
{ name = familyName; value = Other; },
{ name = description; value = Described; },
{ name = vendorID; value = VNDR; },
{ name = versionString; value = "Version 2.0"; }
); });
}"#,
        )
        .unwrap();
        let instance = &font.instances[0];
        assert_eq!(instance.family_name(), Some("Other"));
        assert_eq!(instance.get_default_name("descriptions"), Some("Described"));
        assert_eq!(
            instance.custom_parameters.vendor_id.as_deref(),
            Some("VNDR")
        );
        assert_eq!(
            instance.custom_parameters.version_string.as_deref(),
            Some("Version 2.0")
        );
    }

    #[test]
    fn glyphs2_width_class_custom_instance_parameter() {
        // like weightClass, the parameter overrides the instance's width class
        let font = Font::load_from_string(
            r#"{
familyName = Example;
fontMaster = ({ id = m01; });
unitsPerEm = 1000;
instances = ({ name = Condensed; widthClass = Expanded; customParameters = (
{ name = widthClass; value = 3; }
); });
}"#,
        )
        .unwrap();
        assert_eq!(font.instances[0].width_class, Some(3));
    }

    #[test]
    fn glyphs2_weight_class_custom_instance_parameter() {
        // older glyphs sources can use a custom param in the instance
        // in order to pass a custom value for the weight class.
        let font = Font::load(&glyphs2_dir().join("WeightClassCustomParam.glyphs")).unwrap();
        let mapping = &font.axis_mappings.0.get("Weight").unwrap().0;
        assert_eq!(
            mapping.as_slice(),
            &[
                (OrderedFloat(200f64), OrderedFloat(42f64)),
                (OrderedFloat(700.), OrderedFloat(125.)),
                (OrderedFloat(1000.), OrderedFloat(208.))
            ]
        )
    }
    #[test]
    fn glyphs2_avoid_adding_mapping_from_master() {
        // this source has a master which does not correspond to an instance,
        // but the instances provide a valid non-identity mapping; we should
        // avoid adding the mapping from the master.

        let font = Font::load(&glyphs2_dir().join("master_missing_from_instances.glyphs")).unwrap();

        let mapping = &font.axis_mappings.0.get("Weight").unwrap().0;
        assert_eq!(
            mapping.as_slice(),
            &[
                (OrderedFloat(100f64), OrderedFloat(20f64)),
                (OrderedFloat(300.), OrderedFloat(50.)),
                (OrderedFloat(400.), OrderedFloat(71.)),
                (OrderedFloat(700.), OrderedFloat(156.)),
                (OrderedFloat(900.), OrderedFloat(226.)),
            ]
        )
    }

    #[test]
    fn does_not_truncate_axis_location() {
        let font = Font::load(&glyphs3_dir().join("WghtVar_AxisLocationFloat.glyphs")).unwrap();
        let mapping = &font.axis_mappings.0.get("Weight").unwrap().0;

        // The user location 400.75 must *NOT* be truncated
        assert_eq!(
            mapping.as_slice(),
            &[(OrderedFloat(400.75), OrderedFloat(0f64)),]
        )
    }

    fn make_axis_location_params(values: &[(&str, i64)]) -> RawCustomParameterValue {
        RawCustomParameterValue {
            name: "Axis Location".into(),
            value: Plist::Array(
                values
                    .iter()
                    .map(|(name, loc)| {
                        Plist::Dictionary(BTreeMap::from([
                            ("Axis".into(), Plist::String(name.to_string())),
                            ("Location".into(), Plist::Integer(*loc)),
                        ]))
                    })
                    .collect(),
            ),
            disabled: None,
        }
    }

    #[test]
    fn user_to_design_with_no_axes() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let mut myfont = RawFont {
            font_master: vec![RawFontMaster {
                custom_parameters: RawCustomParameters(vec![make_axis_location_params(&[(
                    "Weight", 400,
                )])]),
                ..Default::default()
            }],
            ..Default::default()
        };

        let _just_dont_crash_plz = user_to_design_from_axis_location(&mut myfont);
    }

    #[test]
    fn user_to_design_with_unknown_axis_location() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let mut myfont = RawFont {
            axes: vec![Axis {
                name: "Weight".into(),
                tag: "wght".into(),
                hidden: None,
                names: Vec::new(),
            }],
            font_master: vec![RawFontMaster {
                custom_parameters: RawCustomParameters(vec![make_axis_location_params(&[
                    ("Weight", 400),
                    ("Italic", 0),
                ])]),
                axes_values: vec![60.0.into()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let _just_dont_crash_plz = user_to_design_from_axis_location(&mut myfont);
    }

    #[test]
    fn axis_location_string_value() {
        let raw = Plist::Dictionary(BTreeMap::from([
            ("Axis".into(), Plist::String("Weight".into())),
            ("Location".into(), Plist::String("42".into())),
        ]));
        assert_eq!(
            Some(AxisLocation {
                axis_name: "Weight".into(),
                location: 42.0.into(),
            }),
            raw.as_axis_location()
        );
    }

    #[test]
    fn glyphs2_unicode_ranges() {
        let font = Font::load(&glyphs2_dir().join("UnicodeRanges.glyphs")).unwrap();
        assert_eq!(
            Some(BTreeSet::from([8])),
            font.custom_parameters.unicode_range_bits
        );
    }

    #[test]
    fn parse_smart_components_v3() {
        // we load from raw directly so that we can skip preprocessing, which would
        // replace the components with the actual outlines
        let font = RawFont::load(&glyphs3_dir().join("SmartComponents.glyphs")).unwrap();
        let font = Font::try_from(font).unwrap();
        let shoulder = font.glyphs.get("_part.shoulder").unwrap();
        assert_eq!(
            shoulder.smart_component_axes,
            BTreeMap::from([
                ("shoulderWidth".into(), 0..=100),
                ("crotchDepth".into(), -100..=0)
            ])
        );

        let m = font.glyphs.get("m").unwrap();
        let expected = [
            Component {
                name: "_part.stem".into(),
                ..Default::default()
            },
            Component {
                name: "_part.shoulder".into(),
                transform: Affine::translate((17., 0.)),
                smart_component_values: BTreeMap::from([
                    ("crotchDepth".into(), -44.28304),
                    ("shoulderWidth".into(), 28.78011),
                ]),
                ..Default::default()
            },
            Component {
                name: "_part.shoulder".into(),
                transform: Affine::translate((180., 1.)),
                smart_component_values: BTreeMap::from([
                    ("crotchDepth".into(), -81.24796),
                    ("shoulderWidth".into(), 0.0),
                ]),
                ..Default::default()
            },
        ];
        assert_eq!(
            m.layers[0].components().cloned().collect::<Vec<_>>(),
            expected
        );
    }

    fn instantiate_shoulder_at(location: &[(&str, f64)]) -> Shape {
        fn make_component_values(inp: &[(&str, f64)]) -> BTreeMap<SmolStr, f64> {
            inp.iter().map(|(k, v)| (k.to_smolstr(), *v)).collect()
        }
        let font = RawFont::load(&glyphs3_dir().join("SmartComponents.glyphs")).unwrap();
        let font = Font::try_from(font).unwrap();

        let smart_comp = font.glyphs.get("_part.shoulder").unwrap();
        let default_pos = Component {
            name: "_part.shoulder".into(),
            smart_component_values: make_component_values(location),
            ..Default::default()
        };

        let instance =
            smart_components::instantiate_for_layer("m01", &default_pos, smart_comp).unwrap();
        assert_eq!(instance.shapes.len(), 1);
        instance.shapes[0].clone()
    }

    #[test]
    fn instantiate_smart_component_at_default() {
        let font = Font::load(&glyphs3_dir().join("SmartComponents.glyphs")).unwrap();
        let smart_comp = font.glyphs.get("_part.shoulder").unwrap();
        let shape = instantiate_shoulder_at(&[("shoulderWidth", 100.), ("crotchDepth", 0.)]);

        assert_eq!(smart_comp.layers[1].layer_id, "m01");
        assert_eq!(shape, smart_comp.layers[1].shapes[0]);
    }

    // https://github.com/googlefonts/glyphsLib/issues/1134
    #[test]
    fn instantiate_smart_component_at_default_empty_values() {
        let font = Font::load(&glyphs3_dir().join("SmartComponents.glyphs")).unwrap();
        let smart_comp = font.glyphs.get("_part.shoulder").unwrap();

        // When a smart component is newly placed without adjusting any slider,
        // Glyphs.app omits the 'piece' attribute, so smart_component_values is empty.
        let component = Component {
            name: "_part.shoulder".into(),
            smart_component_values: BTreeMap::new(),
            ..Default::default()
        };

        let instance =
            smart_components::instantiate_for_layer("m01", &component, smart_comp).unwrap();
        assert_eq!(instance.shapes.len(), 1);

        // Should produce the same result as explicit default values
        let shape_with_explicit_defaults =
            instantiate_shoulder_at(&[("shoulderWidth", 100.), ("crotchDepth", 0.)]);
        assert_eq!(instance.shapes[0], shape_with_explicit_defaults);
    }

    fn missing_poles_font() -> Font {
        // Expected outlines below come from native Glyphs 3.5 (3532) exports.
        Font::load_raw(glyphs2_dir().join("SmartComponentMissingPoles.glyphs")).unwrap()
    }

    fn missing_poles_font_with_upper() -> Font {
        // Add a third layer with its square at x=700, mapped to U's top pole.
        // Its X pole is omitted, so it inherits the default layer's X pole.
        let mut font = missing_poles_font();
        let part = font.glyphs.get_mut("_part").unwrap();
        let mut upper = part.layers[1].clone();
        upper.layer_id = "upper".into();
        let Shape::Path(path) = &mut upper.shapes[0] else {
            panic!("expected path")
        };
        for node in &mut path.nodes {
            node.pt.x += 400.0;
        }
        upper.smart_component_positions = [("U".into(), AxisPole::Max)].into_iter().collect();
        part.layers.push(upper);
        font
    }

    fn assert_smart_component_bounds(
        mut font: Font,
        values: &[(&str, f64)],
        expected_bounds: Rect,
    ) {
        let Shape::Component(component) =
            &mut font.glyphs.get_mut("a").unwrap().layers[0].shapes[0]
        else {
            panic!("expected component")
        };
        component.smart_component_values = values
            .iter()
            .map(|(name, value)| ((*name).into(), *value))
            .collect();
        font.preprocess().unwrap();
        let layer = &font.glyphs.get("a").unwrap().layers[0];
        assert_eq!(layer.shapes.len(), 1);
        let path = layer.shapes[0]
            .as_path()
            .expect("decomposed smart component");
        assert_eq!(path.bbox(), Some(expected_bounds));
    }

    #[test]
    fn missing_default_pole_uses_top() {
        // The default square at x=100 omits X, so it belongs to the top endpoint,
        // X=80. The alternate at x=300 is at X=-20, so X=30 must put the square
        // halfway between them, at x=200.
        assert_smart_component_bounds(
            missing_poles_font(),
            &[("X", 30.0)],
            Rect::new(200.0, 0.0, 220.0, 20.0),
        );
    }

    #[test]
    fn missing_default_pole_with_only_top_layers() {
        // Both layers are at X's top pole, implicitly on the default layer.
        // X=30 must not move the outline; U=50 puts it halfway from x=100 to x=300.
        let mut font = missing_poles_font();
        font.glyphs.get_mut("_part").unwrap().layers[1].smart_component_positions =
            [("X".into(), AxisPole::Max), ("U".into(), AxisPole::Max)]
                .into_iter()
                .collect();
        assert_smart_component_bounds(
            font,
            &[("X", 30.0), ("U", 50.0)],
            Rect::new(200.0, 0.0, 220.0, 20.0),
        );
    }

    #[rstest]
    #[case::bottom(AxisPole::Min, AxisPole::Max)]
    #[case::top(AxisPole::Max, AxisPole::Min)]
    fn missing_alternate_pole_inherits_default(
        #[case] base_pole: AxisPole,
        #[case] alternate_pole: AxisPole,
    ) {
        // The upper square at x=700 omits X and must inherit either default pole.
        // At X=30, U=50, the X and U deltas add 100 and 300 to the default x=100,
        // placing the interpolated square at x=500 for both pole directions.
        let mut font = missing_poles_font_with_upper();
        let part = font.glyphs.get_mut("_part").unwrap();
        part.layers[0]
            .smart_component_positions
            .insert("X".into(), base_pole);
        part.layers[1]
            .smart_component_positions
            .insert("X".into(), alternate_pole);
        assert_smart_component_bounds(
            font,
            &[("X", 30.0), ("U", 50.0)],
            Rect::new(500.0, 0.0, 520.0, 20.0),
        );
    }

    #[test]
    fn empty_default_mapping_participates() {
        // An empty mapping still puts the default layer at both top poles.
        // X=80 selects the default X pole; U=50 adds half the upper layer's delta:
        // 100 + (700 - 100) / 2 = 400. Dropping the default layer would give 500.
        let mut font = missing_poles_font_with_upper();
        let part = font.glyphs.get_mut("_part").unwrap();
        part.layers[0].smart_component_positions.clear();
        part.layers[1].smart_component_positions =
            [("X".into(), AxisPole::Min)].into_iter().collect();
        part.layers[2].smart_component_positions =
            [("U".into(), AxisPole::Min)].into_iter().collect();
        assert_smart_component_bounds(
            font,
            &[("X", 80.0), ("U", 50.0)],
            Rect::new(400.0, 0.0, 420.0, 20.0),
        );
    }

    #[test]
    fn instantiate_smart_component_at_not_default() {
        let Shape::Path(path) =
            instantiate_shoulder_at(&[("shoulderWidth", 0.), ("crotchDepth", -100.)])
        else {
            panic!("wat")
        };
        // the first point is at its lowest value (crotch -100) (first point is at end!)
        assert_eq!(path.nodes.last().unwrap().pt.round().y, 267.0);
        // the shoulder width means the max x is also at its lowest value
        assert_eq!(
            path.nodes.iter().map(|nd| nd.pt.x.round() as i64).max(),
            Some(335)
        );
    }

    impl crate::Path {
        fn bbox(&self) -> Option<Rect> {
            let points = self.to_points();
            let (head, rest) = points.as_slice().split_first()?;
            Some(
                rest.iter()
                    .fold(Rect::ZERO.with_origin(*head), |bbox, pt| bbox.union_pt(*pt)),
            )
        }
    }

    #[test]
    fn smart_component_v2() {
        let font = Font::load(&glyphs2_dir().join("SmartComponent.glyphs")).unwrap();

        let glyph = font.glyphs.get("composite").unwrap();
        let shapes = &glyph.layers[0].shapes;
        let paths = shapes
            .iter()
            .map(|s| s.as_path().unwrap().to_points())
            .collect::<Vec<_>>();
        let expected1 = [(9., 405.), (9., 300.), (276., 300.), (276.0, 405.0)]
            .into_iter()
            .map(Point::from)
            .collect::<Vec<_>>();

        let expected2 = [(9., 405.), (9., 383.), (276., 383.), (276.0, 405.0)]
            .into_iter()
            .map(|pt| Point::from(pt) + Vec2::new(100., 100.))
            .collect::<Vec<_>>();

        assert_eq!(paths, [expected1, expected2]);
    }

    // Instantiating a smart component moves its paths to the end of the
    // layer, so a corner on a path after it has to follow that path.
    // (Iansui's uni80CD)
    #[test]
    fn corner_after_smart_component() {
        let mut font = Font::load_raw(glyphs3_dir().join("SmartComponents.glyphs")).unwrap();
        let line = |x, y| Node {
            pt: Point::new(x, y),
            node_type: NodeType::Line,
        };
        let corner = Layer {
            layer_id: "m01".into(),
            shapes: vec![Shape::Path(crate::Path {
                nodes: vec![line(0., 20.), line(-20., 20.), line(-20., 0.)],
                ..Default::default()
            })],
            ..Default::default()
        };
        font.glyphs.insert(
            "_corner.test".into(),
            Glyph {
                name: "_corner.test".into(),
                layers: vec![corner],
                ..Default::default()
            },
        );
        let layer = &mut font.glyphs.get_mut("n").unwrap().layers[0];
        layer.shapes.push(Shape::Path(crate::Path {
            closed: true,
            nodes: vec![
                line(400., 0.),
                line(500., 0.),
                line(500., 100.),
                line(400., 100.),
            ],
            ..Default::default()
        }));
        layer.hints.push(Hint {
            type_: HintType::Corner,
            name: "_corner.test".into(),
            shape_index: 2,
            node_index: 0,
            scale: Scale::default(),
            alignment: Alignment::OutStroke,
        });
        font.preprocess().unwrap();

        let lengths: Vec<_> = font.glyphs["n"].layers[0]
            .shapes
            .iter()
            .map(|shape| shape.as_path().unwrap().nodes.len())
            .collect();
        assert_eq!(lengths, [11, 6, 20]);
    }

    #[test]
    fn nested_smart_components() {
        // ensure that if a smart component has its own smart components, those
        // get instantiated first.
        //
        // `_part.two` is `[component _part.one, path]` in the file and is used
        // here as a smart component, so it is flattened in file order:
        // components before paths, because glyphsLib walks GSLayer._shapes and
        // a v2 layer's keys are written alphabetically.
        //
        // Expectation taken from glyphsLib rather than reasoning:
        // `glyphsLib.to_ufos(GSFont("NestedSmartComponent.glyphs"))[0]["w"]`
        // has contours with bboxes (0,0,400,100), (0,200,400,400),
        // (500,0,550,100), (500,200,550,400).
        let font = Font::load(&glyphs2_dir().join("NestedSmartComponent.glyphs")).unwrap();
        let glyph = font.glyphs.get("w").unwrap();
        let shapes = &glyph.layers[0].shapes;
        let rects = shapes
            .iter()
            .map(|s| s.as_path().unwrap().bbox().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            rects,
            [
                Rect::new(0., 0., 400., 100.),
                Rect::new(0., 200., 400., 400.),
                Rect::new(500., 0., 550., 100.),
                Rect::new(500., 200., 550., 400.),
            ]
        );
    }

    /// The same glyph is flattened in *two* orders and both are observable.
    ///
    /// `_part.two`'s own outline comes from to_ufo_paths then to_ufo_components,
    /// so its own path comes first and the contour contributed by its smart
    /// component `_part.one` follows — the opposite of the file order used when
    /// it is itself referenced as a smart component, see
    /// [`nested_smart_components`].
    ///
    /// Expectation from glyphsLib: `to_ufos(...)[0]["_part.two"]` has contours
    /// with bboxes (0,200,50,400) then (0,0,50,100).
    #[test]
    fn smart_component_own_outline_keeps_its_paths_first() {
        let font = Font::load(&glyphs2_dir().join("NestedSmartComponent.glyphs")).unwrap();
        let glyph = font.glyphs.get("_part.two").unwrap();
        let rects = glyph.layers[0]
            .shapes
            .iter()
            .map(|s| s.as_path().unwrap().bbox().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            rects,
            [Rect::new(0., 200., 50., 400.), Rect::new(0., 0., 50., 100.)]
        );
    }

    /// Explicit anchors on a composite glyph must not be overridden by
    /// interpolated smart component anchors.
    /// Regression test for <https://github.com/googlefonts/fontc/pull/1892>
    #[test]
    fn smart_component_preserves_explicit_anchors() {
        let font = Font::load(&glyphs3_dir().join("SmartComponentExplicitAnchors.glyphs")).unwrap();
        let glyph = font.glyphs.get("composite").unwrap();
        let layer = &glyph.layers[0];

        // The glyph's explicit anchors should survive smart component instantiation
        let anchor_map: std::collections::HashMap<&str, (f64, f64)> = layer
            .anchors
            .iter()
            .map(|a| (a.name.as_str(), (a.pos.x, a.pos.y)))
            .collect();

        // These are the glyph's own explicit anchor positions, NOT the smart
        // component's interpolated values (which would be (250,600) / (250,0)).
        assert_eq!(
            anchor_map.get("top"),
            Some(&(300.0, 700.0)),
            "explicit 'top' anchor was overridden by smart component"
        );
        assert_eq!(
            anchor_map.get("bottom"),
            Some(&(300.0, 0.0)),
            "explicit 'bottom' anchor was overridden by smart component"
        );
    }

    /// `_`-prefixed anchors on smart components must survive instantiation.
    /// Regression test for <https://github.com/googlefonts/fontc/issues/2010>
    #[test]
    fn smart_component_preserves_underscore_anchors() {
        let font =
            Font::load(&glyphs3_dir().join("SmartComponentUnderscoreAnchors.glyphs")).unwrap();
        let glyph = font.glyphs.get("knmAU").unwrap();
        let layer = &glyph.layers[0];
        let anchor_map: std::collections::HashMap<&str, (f64, f64)> = layer
            .anchors
            .iter()
            .map(|a| (a.name.as_str(), (a.pos.x, a.pos.y)))
            .collect();

        assert_eq!(
            anchor_map.get("_headline"),
            Some(&(135.0, 383.0)),
            "_headline anchor was dropped during smart component instantiation"
        );
        assert_eq!(
            anchor_map.get("top"),
            Some(&(250.0, 600.0)),
            "top anchor was dropped during smart component instantiation"
        );
    }

    #[test]
    fn parse_basic_corner_component_hint() {
        let font = Font::load_raw(glyphs3_dir().join("CornerComponents.glyphs")).unwrap();

        let glyph = font.glyphs.get("aa_simple_angleinstroke").unwrap();
        let hints = &glyph.layers[0].hints;

        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].name, "_corner.one");
        assert_eq!(hints[0].shape_index, 0);
        assert_eq!(hints[0].node_index, 0);
        assert_eq!(hints[0].type_, HintType::Corner);
        assert_eq!(hints[0].scale, Default::default());
        assert_eq!(hints[0].alignment, Alignment::OutStroke);
    }

    #[test]
    fn parse_corner_component_hint_with_scale() {
        let font = Font::load_raw(glyphs3_dir().join("CornerComponents.glyphs")).unwrap();

        let glyph = font.glyphs.get("ac_scale").unwrap();
        let hints = &glyph.layers[0].hints;

        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].name, "_corner.one");
        assert_eq!(hints[0].shape_index, 0);
        assert_eq!(hints[0].node_index, 0);
        assert_eq!(hints[0].type_, HintType::Corner);
        assert_eq!(hints[0].scale, (Scale::new(1.2, 1.5)));
        assert_eq!(hints[0].alignment, Alignment::OutStroke);
    }

    #[test]
    fn parse_corner_component_hint_with_alignment() {
        let font = Font::load_raw(glyphs3_dir().join("CornerComponents.glyphs")).unwrap();

        let glyph = font.glyphs.get("aj_right_alignment").unwrap();
        let hints = &glyph.layers[0].hints;

        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].name, "_corner.one");
        assert_eq!(hints[0].shape_index, 0);
        assert_eq!(hints[0].node_index, 1);
        assert_eq!(hints[0].type_, HintType::Corner);
        assert_eq!(hints[0].scale, Default::default());
        assert_eq!(hints[0].alignment, Alignment::InStroke);
    }

    #[test]
    fn parse_v2_corner_component() {
        let hint_plist = r#"
{
origin = "{0, 0}";
scale = "{0.7, 1}";
type = Corner;
name = _corner.hi;
}
        "#;

        let hint = RawHint::parse_plist(hint_plist).unwrap().to_hint().unwrap();
        assert_eq!(hint.scale.x, 0.7);
        assert_eq!(hint.scale.y, 1.0);
    }

    #[test]
    fn link_metrics_with_first_master_parsing() {
        let font = Font::load(&glyphs3_dir().join("LinkMetricsWithFirstMaster.glyphs")).unwrap();
        assert_eq!(font.masters.len(), 2);

        // First master should NOT have linked metrics
        assert_eq!(
            font.masters[0]
                .custom_parameters
                .link_metrics_with_first_master,
            None
        );
        // Second master should have "Link Metrics With First Master" set to true
        assert_eq!(
            font.masters[1]
                .custom_parameters
                .link_metrics_with_first_master,
            Some(true)
        );
    }

    #[test]
    fn link_metrics_with_master_parsing() {
        let font = Font::load(&glyphs3_dir().join("LinkMetricsWithMaster.glyphs")).unwrap();
        assert_eq!(font.masters.len(), 3);

        // First two masters should NOT have linked metrics
        assert_eq!(
            font.masters[0].custom_parameters.link_metrics_with_master,
            None
        );
        assert_eq!(
            font.masters[1].custom_parameters.link_metrics_with_master,
            None
        );
        // Third master (Black) should link to Bold's master ID
        let link_target = font.masters[2]
            .custom_parameters
            .link_metrics_with_master
            .as_deref();
        assert_eq!(link_target, Some("m02"));
        assert_eq!(font.masters[1].id, "m02");
        assert_eq!(font.masters[1].name, "Bold");
    }

    #[test]
    fn retain_master() {
        let font = Font::load(&glyphs3_dir().join("BagOfStatics.glyphs")).unwrap();
        let mut unknown = font.clone();
        assert!(!unknown.retain_master("nope"));
        assert_eq!(unknown, font);

        for kept in ["m01", "m02"] {
            let mut reduced = font.clone();
            assert!(reduced.retain_master(kept));
            assert_eq!(
                reduced
                    .masters
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>(),
                [kept]
            );
            assert_eq!(reduced.default_master_idx, 0);
            // m01's brace layer goes too: it's elsewhere in the variation space
            let layers: Vec<_> = reduced.glyphs["a"]
                .layers
                .iter()
                .map(|l| l.layer_id.as_str())
                .collect();
            assert_eq!(layers, [kept]);
            assert_eq!(reduced.kerning_ltr.keys().collect::<Vec<_>>(), [kept]);
            assert_eq!(reduced.axes, font.axes);
            assert_eq!(reduced.instances, font.instances);
        }
    }

    #[test]
    fn metrics_source_id_with_first_master() {
        let font = Font::load(&glyphs3_dir().join("LinkMetricsWithFirstMaster.glyphs")).unwrap();

        // First master should return None (uses its own metrics)
        assert_eq!(font.masters[0].metrics_source_id, None);
        // Second master should return first master's ID
        assert_eq!(
            font.masters[1].metrics_source_id.as_ref(),
            Some(&font.masters[0].id)
        );
    }

    #[test]
    fn metrics_source_id_with_master_by_id() {
        let font = Font::load(&glyphs3_dir().join("LinkMetricsWithMaster.glyphs")).unwrap();

        assert_eq!(font.masters[0].metrics_source_id, None);
        assert_eq!(font.masters[1].metrics_source_id, None);
        // Third master (Black) should return second master's ID (Bold)
        assert_eq!(
            font.masters[2].metrics_source_id.as_ref(),
            Some(&font.masters[1].id)
        );
    }

    #[test]
    fn metrics_source_id_with_master_by_name() {
        // Glyphs 2 format uses master names instead of IDs for "Link Metrics With Master"
        let font = Font::load(&glyphs2_dir().join("LinkMetricsWithMasterByName.glyphs")).unwrap();

        assert_eq!(font.masters[0].metrics_source_id, None);
        assert_eq!(font.masters[1].metrics_source_id, None);
        // Third master (Black) links by name "Bold", should resolve to second master's ID
        assert_eq!(
            font.masters[2]
                .custom_parameters
                .link_metrics_with_master
                .as_deref(),
            Some("Bold")
        );
        assert_eq!(
            font.masters[2].metrics_source_id.as_ref(),
            Some(&font.masters[1].id)
        );
    }

    #[test]
    fn metrics_source_id_with_missing_master() {
        let font = Font::load(&glyphs3_dir().join("LinkMetricsWithMissingMaster.glyphs")).unwrap();

        // Second master links to "NonExistent" which doesn't exist
        assert_eq!(
            font.masters[1]
                .custom_parameters
                .link_metrics_with_master
                .as_deref(),
            Some("NonExistent")
        );
        // it should return None and log a warning like glyphsLib does
        assert_eq!(font.masters[1].metrics_source_id, None);
    }

    #[test]
    fn duplicate_custom_params_uses_first_value() {
        // Test that when duplicate custom parameters exist, the first value is used.
        // This matches glyphsLib's behavior where customParameters["key"] returns the
        // first matching item via a simple for-loop iteration.
        let raw_params = RawCustomParameters(vec![
            RawCustomParameterValue {
                name: "Link Metrics With Master".into(),
                value: Plist::String("first_master_id".into()),
                disabled: None,
            },
            RawCustomParameterValue {
                name: "Link Metrics With Master".into(),
                value: Plist::String("second_master_id".into()),
                disabled: None,
            },
        ]);

        let params = raw_params.to_custom_params().unwrap();

        // The first value should win, not the second
        assert_eq!(
            params.link_metrics_with_master.as_deref(),
            Some("first_master_id")
        );
    }

    // from https://github.com/googlefonts/glyphsLib/blob/d42d3b15/tests/builder/custom_params_test.py#L536
    #[test]
    fn parsing_name_table_entries() {
        assert_eq!(
            NameTableEntry::from_str("1024; FOO; BAZ").unwrap(),
            NameTableEntry {
                name_id: 1024,
                platform_id: 3,
                encoding_id: 1,
                lang_id: 0x409,
                value: "FOO; BAZ".into()
            }
        );
        assert_eq!(
            NameTableEntry::from_str("2048 1; FOO").unwrap(),
            NameTableEntry {
                name_id: 2048,
                platform_id: 1,
                encoding_id: 0,
                lang_id: 0,
                value: "FOO".into()
            }
        );
        assert_eq!(
            NameTableEntry::from_str("4096 1 2; FOO").unwrap(),
            NameTableEntry {
                name_id: 4096,
                platform_id: 1,
                encoding_id: 2,
                lang_id: 0,
                value: "FOO".into()
            }
        );
        assert_eq!(
            NameTableEntry::from_str("8192 1 2 3; FOO").unwrap(),
            NameTableEntry {
                name_id: 8192,
                platform_id: 1,
                encoding_id: 2,
                lang_id: 3,
                value: "FOO".into()
            }
        );
        assert_eq!(
            NameTableEntry::from_str("27 3 1 0x404; HEX").unwrap(),
            NameTableEntry {
                name_id: 27,
                platform_id: 3,
                encoding_id: 1,
                lang_id: 0x404,
                value: "HEX".into()
            }
        )
        // this is included in the python but I'm not sure it's well formed?
        // we at least test the hex bit above..
        //assert_eq!(
        //NameTableEntry::from_str("0x4000 074; BAZ").unwrap(),
        //NameTableEntry {
        //name_id: 16384,
        //platform_id: 60,
        //encoding_id: 1,
        //lang_id: 0x409,
        //value: "BAZ".into()
        //}
        //);
    }

    #[test]
    fn parse_color_palette_numeric() {
        let plist = r#"{ colorPalette = 2; }"#;
        let attrs = LayerAttributes::parse_plist(plist).unwrap();
        assert_eq!(attrs.color_palette, Some(2));
    }

    #[test]
    fn parse_color_palette_star() {
        let plist = r#"{ colorPalette = "*"; }"#;
        let attrs = LayerAttributes::parse_plist(plist).unwrap();
        assert_eq!(attrs.color_palette, Some(0xFFFF));
    }

    #[test]
    fn ensure_lang_map_is_sorted() {
        assert!(GLYPHS_TO_OPENTYPE_LANGUAGE_ID.is_sorted())
    }

    #[test]
    fn codepage_bits_from_integers() {
        let plist = Plist::Array(vec![Plist::Integer(1252), Plist::Integer(1258)]);
        assert_eq!(
            plist.as_codepage_bits(),
            Some(BTreeSet::from([0, 8])) // 1252→bit 0 (Latin 1), 1258→bit 8 (Vietnamese)
        );
    }

    #[test]
    fn codepage_bits_from_strings() {
        // "bit N" encodes a raw OS/2 bit position, used e.g. for bit 29 (Macintosh).
        let plist = Plist::Array(vec![
            Plist::String("1252".into()),
            Plist::String("1258".into()),
            Plist::String("bit 29".into()),
        ]);
        assert_eq!(plist.as_codepage_bits(), Some(BTreeSet::from([0, 8, 29])));
    }

    #[test]
    fn read_codepage_range_bits_from_file() {
        // WghtVar_OS2.glyphs has codePageRanges = ("1252", "1250", "949", "437")
        let font = Font::load(&glyphs2_dir().join("WghtVar_OS2.glyphs")).unwrap();
        assert_eq!(
            font.custom_parameters.codepage_range_bits,
            Some(BTreeSet::from([0, 1, 19, 63]))
        );
    }

    #[test]
    fn v2_instance_interpolation_custom_third_axis() {
        // In Glyphs v2, instances store the third axis value as interpolationCustom
        // (masters use customValue). Without the interpolationCustom fallback, the
        // third axis value would incorrectly be 0.0.
        let font =
            Font::load(&glyphs2_dir().join("ThreeAxisWithInterpolationCustom.glyphs")).unwrap();
        assert_eq!(
            vec![
                (
                    "Regular Caption",
                    vec![("Weight", 400.0), ("Width", 100.0), ("Optical Size", 12.0)]
                ),
                (
                    "Bold Display",
                    vec![("Weight", 700.0), ("Width", 100.0), ("Optical Size", 72.0)]
                ),
            ],
            font.instances
                .iter()
                .map(|inst| (
                    inst.name.as_str(),
                    font.axes
                        .iter()
                        .zip(&inst.axes_values)
                        .map(|(a, v)| (a.name.as_str(), v.0))
                        .collect::<Vec<_>>()
                ))
                .collect::<Vec<_>>()
        );
    }

    /// A `.glyphs` that states no version is 1.0, not 0.0.
    ///
    /// glyphsLib's `GSFont.__init__` sets `versionMajor = 1` before parsing
    /// (classes.py:4615) and `_versionMinor = 0` (classes.py:4585); the plist
    /// only overwrites what it mentions. Oracle: `fontmake -o variable` on
    /// `glyphs3/WghtVar.glyphs` with both keys deleted writes
    /// `head.fontRevision = 1.0`.
    #[test]
    fn absent_version_is_one_point_zero() {
        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
familyName = "No Version";
fontMaster = (
{
id = "m01";
}
);
unitsPerEm = 1000;
}"#,
        )
        .unwrap();
        assert_eq!((font.version_major, font.version_minor), (1, 0));
    }

    #[test]
    fn retains_font_level_user_data() {
        // Font-level userData is retained verbatim; glyphs2fontir interprets the
        // featureWriters key from it.
        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
fontMaster = (
{
id = "m01";
}
);
unitsPerEm = 1000;
userData = {
com.github.googlei18n.ufo2ft.featureWriters = (
{
class = KernFeatureWriter;
options = {
mode = append;
};
}
);
};
}"#,
        )
        .unwrap();
        let writers = font
            .user_data
            .get("com.github.googlei18n.ufo2ft.featureWriters")
            .and_then(Plist::as_array)
            .expect("featureWriters retained as an array");
        assert_eq!(writers.len(), 1);
        assert_eq!(
            writers[0].get("class").and_then(Plist::as_str),
            Some("KernFeatureWriter")
        );
    }
}

#[cfg(test)]
mod replace_prefix_and_feature_tests {
    use super::*;
    use std::path::PathBuf;

    fn glyphs3_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/testdata/glyphs3")
    }

    fn load() -> Font {
        Font::load(&glyphs3_dir().join("ReplacePrefixAndFeature.glyphs")).unwrap()
    }

    fn feature_text(font: &Font) -> String {
        font.features
            .iter()
            .filter_map(FeatureSnippet::str_if_enabled)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// The default master's `Replace Prefix` and `Replace Feature` are applied,
    /// and nothing else is.
    ///
    /// Checked against `glyphsLib.to_designspace(font, minimal=True)` on this
    /// same fixture, `ds.findDefault().font.features.text` (glyphsLib 6.13.1),
    /// which differs only in keeping the replaced prefix's `# automatic` line.
    #[test]
    fn applies_the_default_masters_replacements() {
        let font = load();
        assert_eq!(
            "Regular",
            font.default_master().name,
            "not the first master"
        );
        assert_eq!(
            // `Positioning` gets the default master's code under its
            // `# Prefix:` header (its `# automatic` marker goes, as on the
            // static instance path, where glyphsLib would keep it; it is a
            // comment either way); `Untouched` and the
            // `Letters` class are left alone; `liga`'s whole *body* is
            // replaced, `# automatic` included; `salt` is left alone. The Bold
            // master's `pos a 40` and the font-level `pos a 999` are nowhere.
            concat!(
                "@Letters = [ f i a\n];\n",
                "\n",
                "# Prefix: Positioning\n",
                "lookup PositioningA {\n",
                "    pos a 30;\n",
                "} PositioningA;\n",
                "\n",
                "# Prefix: Untouched\n",
                "lookup PositioningB {\n",
                "    pos a 20;\n",
                "} PositioningB;\n",
                "\n",
                "feature liga {\n",
                "sub f i by f_i;\n",
                "sub i f by f_i;\n",
                "} liga;\n",
                "\n",
                "feature salt {\n",
                "sub a by a.alt;\n",
                "} salt;",
            ),
            feature_text(&font)
        );
    }

    /// Every master whose replacements differ from the default master's is
    /// named in the one warning we emit; the default master never is.
    #[test]
    fn names_the_masters_it_ignores() {
        let font = load();
        assert_eq!(
            vec!["Bold"],
            font.masters_with_differing_feature_replacements()
        );
    }

    /// The fixture's instance carries both parameters, so the feature text
    /// asserted above is also proof they are not applied when the font is
    /// loaded (only `apply_instance_parameters` does, for a static build of
    /// that instance): they would make the `Positioning` prefix `pos a 777`
    /// and rewrite `salt`.
    #[test]
    fn an_instances_replacements_wait_for_its_static_build() {
        let font = load();
        let instance = font.instances.first().expect("an instance");
        assert_eq!("Regular", instance.name);
        let raw = RawFont::load(&glyphs3_dir().join("ReplacePrefixAndFeature.glyphs")).unwrap();
        let names = raw.instances[0]
            .custom_parameters
            .0
            .iter()
            .map(|param| param.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(vec!["Replace Prefix", "Replace Feature"], names);
        assert!(
            !feature_text(&font).contains("777"),
            "the instance's replacement must not reach the font's features"
        );
    }

    #[test]
    fn splits_on_the_first_semicolon_only() {
        // whitespace either side of the separator goes, everything after the
        // first ';' is code
        assert_eq!(
            Some(("liga".into(), "sub f i by f_i;".to_string())),
            split_replacement("liga ;\n sub f i by f_i;")
        );
    }

    #[test]
    fn a_value_with_no_semicolon_is_ignored() {
        assert_eq!(None, split_replacement("Positioning"));
    }
}

/// An instance's glyph-set parameters, as a static build of it applies them.
#[cfg(test)]
mod instance_glyph_parameters {
    use super::*;

    /// A one-master font with glyphs `a`, `b`, `a.ss01`, `b.ss01`, `c.cv01`
    /// (each as wide as its index, to tell the drawings apart), the features
    /// `ss01` and `liga`, and one instance with `params`.
    fn font_with_instance(params: &str) -> Font {
        let glyph = |name: &str, width: usize| {
            format!(
                "{{ glyphname = \"{name}\"; layers = ({{ layerId = m01; width = {width}; }}); }},"
            )
        };
        let glyphs: String = ["a", "b", "a.ss01", "b.ss01", "c.cv01"]
            .iter()
            .enumerate()
            .map(|(i, name)| glyph(name, i + 1))
            .collect();
        let mut font = Font::load_from_string(&format!(
            r#"{{
.formatVersion = 3;
familyName = Test;
fontMaster = ({{ id = m01; }});
features = (
{{ tag = ss01; code = "sub a by a.ss01;"; }},
{{ tag = liga; code = "sub a b by c.cv01;"; }}
);
glyphs = ({glyphs});
instances = ({{ name = Regular; customParameters = ({params}); }});
unitsPerEm = 1000;
}}"#
        ))
        .unwrap();
        font.apply_instance_parameters(0);
        font
    }

    fn width(font: &Font, name: &str) -> f64 {
        font.glyphs[name].layers[0].width.into_inner()
    }

    fn exported(font: &Font) -> Vec<&str> {
        font.glyphs
            .values()
            .filter(|glyph| glyph.export)
            .map(|glyph| glyph.name.as_str())
            .collect()
    }

    #[test]
    fn wildcards_match_any_run_of_characters() {
        for (pattern, name, matches) in [
            ("a", "a", true),
            ("a", "a.ss01", false),
            ("*.ss01", "a.ss01", true),
            ("*.ss01", "a.ss01.ss02", false),
            ("*.ss01*", "a.ss01.ss02", true),
            ("*.cv0*", "c.cv01", true),
            ("a*", "b", false),
            ("*", "anything", true),
            // the pattern's ends can't overlap
            ("a*a", "a", false),
        ] {
            assert_eq!(wildcard_match(pattern, name), matches, "{pattern} ~ {name}");
        }
    }

    #[test]
    fn a_wildcard_rename_swaps_every_glyph_it_matches() {
        let font = font_with_instance(r#"{ name = "Rename Glyphs"; value = ("*.ss01=*"); }"#);
        assert_eq!(
            (width(&font, "a"), width(&font, "a.ss01")),
            (3.0, 1.0),
            "a and a.ss01 swap"
        );
        assert_eq!((width(&font, "b"), width(&font, "b.ss01")), (4.0, 2.0));
        assert_eq!(width(&font, "c.cv01"), 5.0, "c.cv01 has no c to swap with");
    }

    #[test]
    fn a_rename_to_a_name_no_glyph_has_renames() {
        let font = font_with_instance(r#"{ name = "Rename Glyphs"; value = ("*.cv01=*.ss03"); }"#);
        assert!(!font.glyphs.contains_key("c.cv01"));
        assert_eq!(width(&font, "c.ss03"), 5.0);
        assert_eq!(font.glyphs["c.ss03"].name, "c.ss03");
        assert!(font.glyphs["c.ss03"].export);
        assert_eq!(font.glyphs["c.ss03"].production_name, None);
        assert!(font.glyph_order.iter().all(|name| name != "c.cv01"));
    }

    fn renamed_font(parameters: &str) -> Font {
        let mut font = Font::load_from_string(&format!(
            r#"{{
.formatVersion = 3;
familyName = Test;
fontMaster = ({{ id = m01; }});
glyphs = (
{{ glyphname = S; layers = ({{ layerId = m01; width = 1; }}); }},
{{ glyphname = S.cv01; layers = ({{ layerId = m01; width = 2; shapes = ({{ ref = bar; }}); }}); }},
{{ glyphname = bar; layers = ({{ layerId = m01; width = 3; }}); }},
{{ glyphname = bar.cv01; layers = ({{ layerId = m01; width = 4; }}); }},
{{ glyphname = dollar; layers = ({{ layerId = m01; width = 5; shapes = ({{ ref = S.cv01; }}); }}); }},
{{ glyphname = T.cv01.ss02; layers = ({{ layerId = m01; width = 6; shapes = ({{ closed = 1; nodes = ((0,0,l),(1,0,l),(1,1,l)); }}, {{ ref = S.cv01; }}); }}); }}
);
instances = ({{ name = Regular; customParameters = ({parameters}); }});
unitsPerEm = 1000;
}}"#
        ))
        .unwrap();
        font.apply_instance_parameters(0);
        font
    }

    fn refs(font: &Font, name: &str) -> Vec<SmolStr> {
        font.glyphs[name].layers[0]
            .components()
            .map(|c| c.name.clone())
            .collect()
    }

    // As in Glyphs 3.5's and 4.1's exports: a glyph the renames give a new
    // name keeps its components' drawings; any other glyph keeps their
    // names, even where the instance removes the glyph a name now has.
    #[test]
    fn a_component_follows_its_name_unless_its_glyph_is_renamed() {
        let font = renamed_font(
            r#"{ name = "Rename Glyphs"; value = ("*.cv01.ss02=*.ss02", "*.cv01=*"); },
{ name = "Remove Glyphs"; value = ("*.cv01"); }"#,
        );
        // dollar isn't renamed: it shows what S.cv01 is now, S's drawing
        assert_eq!(refs(&font, "dollar"), ["S.cv01"]);
        assert_eq!(width(&font, "S.cv01"), 1.0);
        // T.cv01.ss02 is moved to T.ss02 and keeps the S.cv01 drawing, now S
        assert!(!font.glyphs.contains_key("T.cv01.ss02"));
        assert_eq!(refs(&font, "T.ss02"), ["S"]);
        assert_eq!(width(&font, "S"), 2.0);
        // S, swapped with S.cv01, keeps that drawing's bar, now bar.cv01
        assert_eq!(refs(&font, "S"), ["bar.cv01"]);
        assert_eq!(width(&font, "bar.cv01"), 3.0);
    }

    // Glyphs decomposes the glyphs 'Decompose Glyphs' lists before it
    // renames, so they keep the drawings their components have in the source.
    #[test]
    fn decompose_glyphs_keeps_the_source_drawing_through_renames() {
        let font = renamed_font(
            r#"{ name = "Decompose Glyphs"; value = (dollar); },
{ name = "Rename Glyphs"; value = ("*.cv01=*"); },
{ name = "Remove Glyphs"; value = ("*.cv01"); }"#,
        );
        assert_eq!(refs(&font, "dollar"), ["S.cv01.before-rename"]);
        let kept = &font.glyphs["S.cv01.before-rename"];
        assert!(!kept.export);
        assert_eq!(kept.layers[0].width, 2.0);
        assert_eq!(refs(&font, "S.cv01.before-rename"), ["bar.before-rename"]);
        assert_eq!(width(&font, "bar.before-rename"), 3.0);
        assert!(font.glyph_order.iter().any(|n| n == "bar.before-rename"));
        // without a rename, nothing is copied
        let font = renamed_font(r#"{ name = "Decompose Glyphs"; value = (dollar); }"#);
        assert_eq!(refs(&font, "dollar"), ["S.cv01"]);
        assert!(!font.glyphs.contains_key("S.cv01.before-rename"));
    }

    fn aligned_font(glyphs: &str, parameters: &str) -> Font {
        let mut font = Font::load_from_string(&format!(
            r#"{{
.formatVersion = 3;
familyName = Test;
fontMaster = ({{ id = m01; }});
glyphs = (
{glyphs}
);
instances = ({{ name = Regular; customParameters = ({parameters}); }});
unitsPerEm = 1000;
}}"#
        ))
        .unwrap();
        font.apply_instance_parameters(0);
        font
    }

    fn offset(font: &Font, glyph: &str, index: usize) -> (f64, f64) {
        let Shape::Component(component) = &font.glyphs[glyph].layers[0].shapes[index] else {
            panic!("{glyph}'s shape {index} is not a component");
        };
        let [.., x, y] = component.transform.as_coeffs();
        (x, y)
    }

    // A ligature of parts joined by anchors, whose parts a rename swaps for
    // narrower ones: Glyphs attaches each part again, by the anchor it names
    // where it names one.
    #[test]
    fn components_attach_again_by_anchors_after_a_rename() {
        let font = aligned_font(
            r##"{ glyphname = _left; export = 0; layers = ({ layerId = m01; width = 500; anchors = ({ name = "#join"; pos = (500,100); }, { name = "#join_top"; pos = (400,700); }); }); },
{ glyphname = _left.ss01; export = 0; layers = ({ layerId = m01; width = 300; anchors = ({ name = "#join"; pos = (300,90); }, { name = "#join_top"; pos = (250,600); }); }); },
{ glyphname = _right; export = 0; layers = ({ layerId = m01; width = 400; anchors = ({ name = "_#join"; pos = (0,100); }); }); },
{ glyphname = _top; export = 0; layers = ({ layerId = m01; width = 200; anchors = ({ name = "_#join"; pos = (20,0); }); }); },
{ glyphname = lig; layers = ({ layerId = m01; width = 900; shapes = (
  { alignment = -1; pos = (10,0); ref = _left; },
  { pos = (510,0); ref = _right; },
  { anchor = "#join_top"; pos = (390,700); ref = _top; }
); }); },
{ glyphname = lig.fixed; layers = ({ layerId = m01; width = 900; shapes = (
  { alignment = -1; pos = (10,0); ref = _left; },
  { alignment = -1; pos = (510,0); ref = _right; }
); }); }"##,
            r#"{ name = "Rename Glyphs"; value = ("*.ss01=*"); }"#,
        );
        // _left is now 300 wide, its #join at (300,90) and #join_top at (250,600)
        assert_eq!(offset(&font, "lig", 0), (10.0, 0.0), "alignment -1 stays");
        assert_eq!(offset(&font, "lig", 1), (310.0, -10.0));
        assert_eq!(offset(&font, "lig", 2), (240.0, 600.0));
        assert_eq!(width(&font, "lig"), 900.0, "the width stays");
        assert_eq!(offset(&font, "lig.fixed", 1), (510.0, 0.0));
    }

    // Glyphs leaves the components of a layer that also has paths where
    // they are, though their anchors no longer meet.
    #[test]
    fn components_beside_a_path_stay_where_they_are() {
        let font = aligned_font(
            r##"{ glyphname = _left; export = 0; layers = ({ layerId = m01; width = 500; anchors = ({ name = "#join"; pos = (500,100); }); }); },
{ glyphname = _left.ss01; export = 0; layers = ({ layerId = m01; width = 300; anchors = ({ name = "#join"; pos = (300,90); }); }); },
{ glyphname = _right; export = 0; layers = ({ layerId = m01; width = 400; anchors = ({ name = "_#join"; pos = (0,100); }); }); },
{ glyphname = lig; layers = ({ layerId = m01; width = 900; shapes = (
  { alignment = -1; pos = (10,0); ref = _left; },
  { pos = (510,0); ref = _right; },
  { closed = 1; nodes = ((0,0,l),(900,0,l),(900,10,l),(0,10,l)); }
); }); }"##,
            r#"{ name = "Rename Glyphs"; value = ("*.ss01=*"); }"#,
        );
        assert_eq!(offset(&font, "lig", 1), (510.0, 0.0));
    }

    // A component that is its glyph's only shape is aligned where the glyph
    // is its `.case` variant, or where it is a letter; as in Glyphs' exports
    // of glyphs3/FG396Oracle.glyphs.
    #[test]
    fn a_lone_component_aligns_in_a_case_variant_or_a_letter() {
        let font = aligned_font(
            r#"{ glyphname = bar; unicode = 124; layers = ({ layerId = m01; width = 600; }); },
{ glyphname = bar.case; layers = ({ layerId = m01; width = 700; shapes = ({ pos = (10,100); ref = bar; }); }); },
{ glyphname = bar.alt; layers = ({ layerId = m01; width = 700; shapes = ({ pos = (10,100); ref = bar; }); }); },
{ glyphname = bar.case.ss01; layers = ({ layerId = m01; width = 700; shapes = ({ pos = (10,100); ref = bar; }); }); },
{ glyphname = barright.case; layers = ({ layerId = m01; width = 700; shapes = ({ angle = 180; pos = (700,800); ref = bar.case; }); }); },
{ glyphname = barflip.case; layers = ({ layerId = m01; width = 700; shapes = ({ pos = (700,0); ref = bar.case; scale = (-1,1); }); }); },
{ glyphname = bar.case.fixed; layers = ({ layerId = m01; width = 700; shapes = ({ alignment = -1; pos = (10,100); ref = bar; }); }); },
{ glyphname = S; unicode = 83; layers = ({ layerId = m01; width = 1000; }); },
{ glyphname = dollar; unicode = 36; layers = ({ layerId = m01; width = 1100; shapes = ({ pos = (50,0); ref = S; }); }); }"#,
            "",
        );
        for (glyph, at, advance) in [
            ("bar.case", (0.0, 100.0), 600.0),
            ("bar.alt", (10.0, 100.0), 700.0),
            ("bar.case.ss01", (10.0, 100.0), 700.0),
            // turned and flipped copies of bar.case take its aligned width
            ("barright.case", (600.0, 800.0), 600.0),
            ("barflip.case", (600.0, 0.0), 600.0),
            ("bar.case.fixed", (10.0, 100.0), 700.0),
            ("dollar", (0.0, 0.0), 1000.0),
        ] {
            assert_eq!(
                (offset(&font, glyph, 0), width(&font, glyph)),
                (at, advance),
                "{glyph}"
            );
        }
    }

    #[test]
    fn a_drawing_keeps_whether_its_glyph_exports() {
        let mut font = Font::load_from_string(
            r#"{
.formatVersion = 3;
familyName = Test;
fontMaster = ({ id = m01; });
glyphs = (
{ glyphname = a; layers = ({ layerId = m01; width = 1; }); },
{ glyphname = a.cv01; export = 0; layers = ({ layerId = m01; width = 2; }); },
{ glyphname = b.cv01; export = 0; layers = ({ layerId = m01; width = 3; }); }
);
instances = ({ name = Regular; customParameters = ({ name = "Rename Glyphs"; value = ("*.cv01=*.ss01"); }, { name = "Rename Glyphs"; value = ("a.ss01=a"); }); });
unitsPerEm = 1000;
}"#,
        )
        .unwrap();
        font.apply_instance_parameters(0);
        // `a` exports, with the drawing of a glyph that didn't
        assert_eq!(width(&font, "a"), 2.0);
        assert!(font.glyphs["a"].export);
        assert!(!font.glyphs["a"].drawing_exports);
        assert!(font.glyphs["a.ss01"].drawing_exports);
        // a moved glyph exports, its drawing still the one that didn't
        assert!(font.glyphs["b.ss01"].export);
        assert!(!font.glyphs["b.ss01"].drawing_exports);
    }

    #[test]
    fn every_copy_of_a_parameter_applies() {
        let font = font_with_instance(
            r#"{ name = "Rename Glyphs"; value = ("a=a.ss01"); },
{ name = "Remove Glyphs"; value = ("*.cv01"); },
{ name = "Rename Glyphs"; value = ("b=b.ss01"); },
{ name = "Remove Glyphs"; value = ("*.ss01"); }"#,
        );
        assert_eq!((width(&font, "a"), width(&font, "b")), (3.0, 4.0));
        assert_eq!(exported(&font), vec!["a", "b"]);
    }

    #[test]
    fn removed_glyphs_are_removed_after_renames() {
        // what a source that swaps in its alternates and drops them says
        let font = font_with_instance(
            r#"{ name = "Remove Glyphs"; value = ("*.ss01"); },
{ name = "Rename Glyphs"; value = ("*.ss01=*"); }"#,
        );
        assert_eq!(exported(&font), vec!["a", "b", "c.cv01"]);
        assert_eq!(width(&font, "a"), 3.0, "the alternate's drawing stays");
    }

    #[test]
    fn removed_features_are_not_compiled() {
        let font = font_with_instance(r#"{ name = "Remove Features"; value = ("ss01"); }"#);
        let tags: Vec<_> = font
            .features
            .iter()
            .filter_map(|feature| match &feature.kind {
                FeatureKind::Feature(tag) => Some(tag.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(tags, vec!["liga"]);
    }

    /// The instance's features, as the code each compiles to.
    fn automatic_code_after(params: &str) -> Vec<String> {
        let glyphs: String = ["a", "a.ss01", "c.cv01"]
            .iter()
            .map(|name| {
                format!(
                    "{{ glyphname = \"{name}\"; layers = ({{ layerId = m01; width = 1; }}); }},"
                )
            })
            .collect();
        let mut font = Font::load_from_string(&format!(
            r#"{{
.formatVersion = 3;
familyName = Test;
fontMaster = ({{ id = m01; }});
classes = (
{{ automatic = 1; name = Letters; code = "a a.ss01 c.cv01"; }},
{{ name = Manual; code = "c.cv01"; }}
);
features = (
{{ automatic = 1; tag = aalt; code = "feature ss01;\nfeature cv01;\n"; }},
{{ automatic = 1; tag = ss01; code = "sub a by a.ss01;\n"; }},
{{ automatic = 1; tag = cv01; code = "sub a by c.cv01;\n"; }}
);
glyphs = ({glyphs});
instances = ({{ name = Regular; customParameters = ({params}); }});
unitsPerEm = 1000;
}}"#
        ))
        .unwrap();
        font.apply_instance_parameters(0);
        font.features.iter().map(|f| f.content.clone()).collect()
    }

    #[test]
    fn automatic_code_loses_the_glyphs_an_instance_removes() {
        // as Glyphs writes its automatic code again for the instance; the
        // class written by hand is left as it is, and fails as it does in
        // Glyphs
        assert_eq!(
            automatic_code_after(r#"{ name = "Remove Glyphs"; value = ("*.cv01"); }"#),
            vec![
                "# automatic\n@Letters = [ a a.ss01\n];",
                "@Manual = [ c.cv01\n];",
                "feature aalt {\n# automatic\nfeature ss01;\n\n} aalt;",
                "feature ss01 {\n# automatic\nsub a by a.ss01;\n\n} ss01;",
            ]
        );
    }

    #[test]
    fn a_moved_glyph_keeps_its_place_in_automatic_classes() {
        let code =
            automatic_code_after(r#"{ name = "Rename Glyphs"; value = ("c.cv01=c.ss02"); }"#);
        assert_eq!(code[0], "# automatic\n@Letters = [ a a.ss01 c.ss02\n];");
        // the rule naming the old name goes; Glyphs' generated cv01 has none
        assert_eq!(code.len(), 4, "{code:#?}");
    }

    #[test]
    fn a_path_with_stroke_attributes_has_a_stroke() {
        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
familyName = Test;
fontMaster = ({ id = m01; });
glyphs = (
{ glyphname = stroked; layers = ({ layerId = m01; width = 600; shapes = (
{ attr = { lineCapEnd = 2; lineCapStart = "1"; strokeHeight = "64"; strokePos = -1; strokeWidth = 60; };
closed = 0; nodes = ((100,300,l), (500,300,l)); }
); }); },
{ glyphname = open; layers = ({ layerId = m01; width = 600; shapes = (
{ closed = 0; nodes = ((100,300,l), (500,300,l)); }
); }); },
{ glyphname = filled; layers = ({ layerId = m01; width = 600; shapes = (
{ attr = { strokePos = 0; lineCapStart = "1"; };
closed = 1; nodes = ((100,300,l), (500,300,l), (500,0,l)); }
); }); }
);
unitsPerEm = 1000;
}"#,
        )
        .unwrap();
        let stroke = |name: &str| match &font.glyphs[name].layers[0].shapes[0] {
            Shape::Path(path) => path.attributes.stroke.clone(),
            Shape::Component(_) => panic!("{name} draws a path"),
        };
        assert_eq!(
            stroke("stroked"),
            Some(PathStroke {
                width: Some(60.0.into()),
                height: Some(64.0.into()),
                position: Some((-1.0).into()),
                // quoted or not
                line_cap_start: Some(1.0.into()),
                line_cap_end: Some(2.0.into()),
                fill: false,
            })
        );
        assert_eq!(stroke("open"), None);
        // a stroke position or line caps without a width are not a stroke
        assert_eq!(stroke("filled"), None);
    }
}
