//! The variable fonts a designspace defines, and the part of the designspace
//! each one is built from, as fontTools' `getVariableFonts` and
//! `splitVariableFonts` see them.
//!
//! A designspace 5 document can have discrete axes, whose values don't
//! interpolate (`<axis tag="ital" values="0 1">`), and can list the variable
//! fonts it makes (`<variable-fonts>`): each a region of the designspace, a
//! range on some axes and a single value on the others. fontc compiles one
//! font at a time, so the document is first cut down to the region, the way
//! fontTools' `_extractSubSpace` cuts it: an axis held at a single value leaves
//! the document, with the sources, instances and rule conditions outside the
//! region, and a range narrows its axis. Nothing is interpolated. What is left
//! has no discrete axis and compiles like any other designspace.
//!
//! The STAT table is the exception. fontmake makes it from the whole
//! document's axes and the labels inside the region, so a variable font still
//! names the axes it was cut from, with only the labels it can reach.
//!
//! A static instance is built from the part of the designspace at its
//! discrete location, as fontmake builds each interpolable part's instances
//! (`splitInterpolable`). That part gives an instance the names its axis
//! labels make (fontTools' `getStatNames`) where it states none: above all
//! the style-map names (name IDs 1 and 2, the RIBBI bits of fsSelection), so
//! an instance that says only `stylename="Bold Italic"` is the bold italic of
//! its family, `Baskervville Regular`.
//!
//! <https://github.com/fonttools/fonttools/blob/main/Lib/fontTools/designspaceLib/split.py>

use std::path::Path;

use fontir::{
    error::Error,
    instance::InstanceSpec,
    ir::{AxisValueLabel, StatAxis},
};
use norad::designspace::{self, DesignSpaceDocument, SubsetValue};
use ordered_float::OrderedFloat;
use plist::{Dictionary, Value};
use write_fonts::types::Fixed;

use crate::{
    instance::{RawAxis, raw_axes},
    toir::to_ir_axis,
};

/// What a region holds of one axis, in user coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Extent {
    /// A range of the axis, which varies in the font
    Range { min: f64, default: f64, max: f64 },
    /// One value: the axis doesn't vary in the font
    Value(f64),
}

impl Extent {
    fn contains(&self, value: f64) -> bool {
        // Compared as the font stores them, so a value mapped back from design
        // space with float noise still lands where it was meant to
        let value = Fixed::from_f64(value);
        match self {
            Extent::Range { min, max, .. } => {
                Fixed::from_f64(*min) <= value && value <= Fixed::from_f64(*max)
            }
            Extent::Value(v) => Fixed::from_f64(*v) == value,
        }
    }
}

/// A region of a designspace: what it holds of each axis, in axis order.
pub(crate) type Region = Vec<Extent>;

/// A variable font the designspace defines, explicitly in `<variable-fonts>`
/// or, when there is no such element, implicitly, one per combination of
/// discrete axis values.
#[derive(Debug, Clone, PartialEq)]
pub struct VariableFont {
    /// Its name: what `--variable-font` selects it by
    pub name: String,
    /// The file name the designspace gives it, if any
    pub filename: Option<String>,
    /// The part of the designspace it covers
    pub(crate) region: Region,
    /// Its `<lib>`, which the cut-down designspace's lib takes on
    pub(crate) lib: Dictionary,
}

/// The variable fonts the designspace at `path` defines, like fontTools'
/// `DesignSpaceDocument.getVariableFonts`.
///
/// Without a `<variable-fonts>` element there is one per combination of
/// discrete axis values, named after the designspace file
/// (`MyFont-VF-ital0.0`); with no discrete axis, that is one font,
/// `MyFont-VF`, which covers everything.
pub fn variable_fonts(
    designspace: &DesignSpaceDocument,
    path: &Path,
) -> Result<Vec<VariableFont>, Error> {
    if !designspace.variable_fonts.is_empty() {
        return designspace
            .variable_fonts
            .iter()
            .map(|font| {
                Ok(VariableFont {
                    name: font.name.clone(),
                    filename: font.filename.clone(),
                    region: user_region(designspace, font)?,
                    lib: font.lib.clone(),
                })
            })
            .collect();
    }

    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    // fontTools takes the extension off whatever the path ends in, so a
    // "Foo.ufo.json" is "Foo.ufo"
    let basename = format!("{stem}-VF");
    let mut fonts = vec![(basename, Vec::with_capacity(designspace.axes.len()))];
    for axis in &designspace.axes {
        fonts = match &axis.values {
            None => fonts
                .into_iter()
                .map(|(name, mut region)| {
                    region.push(full_range(axis));
                    (name, region)
                })
                .collect(),
            // itertools.product: the first axis varies slowest
            Some(values) => fonts
                .into_iter()
                .flat_map(|(name, region)| {
                    values.iter().map(move |value| {
                        let mut region = region.clone();
                        region.push(Extent::Value(*value));
                        (
                            format!("{name}-{}{}", axis.tag, python_float(*value)),
                            region,
                        )
                    })
                })
                .collect(),
        };
    }
    Ok(fonts
        .into_iter()
        .map(|(name, region)| VariableFont {
            name,
            filename: None,
            region,
            lib: Dictionary::new(),
        })
        .collect())
}

/// A float as Python's `str` writes it, as in fontTools' implicit font names.
fn python_float(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{value:.1}")
    } else {
        format!("{value:?}")
    }
}

/// The whole of a continuous axis; a discrete one at its default.
fn full_range(axis: &designspace::Axis) -> Extent {
    match (axis.minimum, axis.maximum) {
        (Some(min), Some(max)) => Extent::Range {
            min,
            default: axis.default,
            max,
        },
        _ => Extent::Value(axis.default),
    }
}

/// The region a `<variable-font>` covers, like fontTools' `getVFUserRegion`:
/// a range subset's omitted bounds are the axis's, and its default, the axis
/// default unless given, is clamped to it; an axis the font doesn't mention
/// is held at its default.
fn user_region(
    designspace: &DesignSpaceDocument,
    font: &designspace::VariableFont,
) -> Result<Region, Error> {
    let invalid = |reason: String| Error::InvalidVariableFont {
        name: font.name.clone(),
        reason,
    };
    for subset in &font.axis_subsets {
        if !designspace.axes.iter().any(|axis| axis.name == subset.name) {
            return Err(invalid(format!(
                "its axis-subset names no axis of the designspace, \"{}\"",
                subset.name
            )));
        }
    }
    designspace
        .axes
        .iter()
        .map(|axis| {
            let Some(subset) = font.axis_subsets.iter().find(|s| s.name == axis.name) else {
                return Ok(Extent::Value(axis.default));
            };
            match subset.value {
                SubsetValue::Discrete(value) => Ok(Extent::Value(value)),
                SubsetValue::Range {
                    minimum,
                    default,
                    maximum,
                } => {
                    let (Some(axis_min), Some(axis_max)) = (axis.minimum, axis.maximum) else {
                        return Err(invalid(format!(
                            "it selects a range of the discrete axis \"{}\"; give a uservalue",
                            axis.name
                        )));
                    };
                    let min = minimum.map_or(axis_min, |m| m.max(axis_min));
                    let max = maximum.map_or(axis_max, |m| m.min(axis_max));
                    let (min, max) = if min <= max { (min, max) } else { (max, min) };
                    let default = default.unwrap_or(axis.default).clamp(min, max);
                    Ok(Extent::Range { min, default, max })
                }
            }
        })
        .collect()
}

/// Whether the region is the whole designspace, which leaves nothing to cut.
pub(crate) fn is_whole(designspace: &DesignSpaceDocument, region: &Region) -> bool {
    designspace
        .axes
        .iter()
        .zip(region)
        .all(|(axis, extent)| axis.values.is_none() && *extent == full_range(axis))
}

/// Whether the designspace has a discrete axis.
pub(crate) fn has_discrete_axes(designspace: &DesignSpaceDocument) -> bool {
    designspace.axes.iter().any(|axis| axis.values.is_some())
}

/// The interpolable part of the designspace around a location: every
/// continuous axis whole and every discrete one at the location's value,
/// like a part of fontTools' `splitInterpolable`.
pub(crate) fn around(designspace: &DesignSpaceDocument, user_location: &[f64]) -> Region {
    designspace
        .axes
        .iter()
        .zip(user_location)
        .map(|(axis, value)| match axis.values {
            Some(_) => Extent::Value(*value),
            None => full_range(axis),
        })
        .collect()
}

/// A location in user coordinates on every axis, a dimension the location
/// leaves out taking the axis default, like fontTools' `getFullUserLocation`.
fn full_user_location(
    axes: &[RawAxis],
    designspace: &DesignSpaceDocument,
    dims: &[designspace::Dimension],
) -> Vec<f64> {
    axes.iter()
        .zip(&designspace.axes)
        .map(|(raw, axis)| {
            dims.iter()
                .find(|d| d.name == axis.name)
                .and_then(|d| match (d.uservalue, d.xvalue) {
                    (Some(user), _) => Some(user),
                    (None, Some(design)) => Some(raw.to_user(design)),
                    (None, None) => None,
                })
                .unwrap_or(axis.default)
        })
        .collect()
}

/// The user location of the instance at `index`, on every axis.
pub(crate) fn instance_location(
    designspace: &DesignSpaceDocument,
    index: usize,
) -> Result<Vec<f64>, Error> {
    let axes = raw_axes(designspace)?;
    Ok(full_user_location(
        &axes,
        designspace,
        &designspace.instances[index].location,
    ))
}

/// The user location `--instance` asks for, to find the interpolable part of
/// the designspace to pin it in: the instance's of that name, else of the
/// only design with that style name, else the axis position it gives
/// (`wght=500,ital=1`), axes it leaves out at their default.
pub(crate) fn requested_location(
    designspace: &DesignSpaceDocument,
    names: &[String],
    style_names: &[String],
    requested: &str,
) -> Result<Vec<f64>, Error> {
    if let Some(index) = names.iter().position(|name| name == requested) {
        return instance_location(designspace, index);
    }
    let mut styled: Vec<usize> = Vec::new();
    for (index, style) in style_names.iter().enumerate() {
        if style == requested && !styled.iter().any(|i| names[*i] == names[index]) {
            styled.push(index);
        }
    }
    if let [index] = styled.as_slice() {
        return instance_location(designspace, *index);
    }
    if let Ok(InstanceSpec::Location(location)) = requested.parse::<InstanceSpec>() {
        return designspace
            .axes
            .iter()
            .map(|axis| {
                let tag = to_ir_axis(axis)?.tag;
                Ok(location
                    .get(tag)
                    .map(|coord| coord.to_f64())
                    .unwrap_or(axis.default))
            })
            .collect();
    }
    Err(Error::InvalidInstance {
        name: requested.to_string(),
        reason: if styled.is_empty() {
            "no instance has that name".to_string()
        } else {
            "it is the style name of several instances; select one by its full name".to_string()
        },
    })
}

/// The designspace cut down to the region, like fontTools' `_extractSubSpace`
/// (with locations expanded to every axis).
///
/// An axis held at a value leaves it, and a range narrows its axis to the
/// range, keeping the mappings inside it. Sources and instances outside the
/// region leave it too, and those left lose their dimensions on the axes that
/// left. A rule condition on an axis that left is decided at its value: met,
/// it is dropped; not met, its condition set is. The lib takes on `lib`, the
/// variable font's own.
///
/// `names` are the instances' names in the whole designspace; an instance
/// without a name attribute keeps the one it has there, so `--instance`
/// finds it under the same name.
///
/// With `make_names`, as fontTools' `splitInterpolable` cuts the part a static
/// is built from, an instance takes the names [`stat_names`] gives its
/// location wherever it states none.
pub(crate) fn cut(
    designspace: &DesignSpaceDocument,
    region: &Region,
    lib: &Dictionary,
    names: &[String],
    make_names: bool,
) -> Result<DesignSpaceDocument, Error> {
    let axes = raw_axes(designspace)?;
    let in_region = |location: &[f64]| {
        region
            .iter()
            .zip(location)
            .all(|(extent, value)| extent.contains(*value))
    };
    let pinned = |name: &str| {
        designspace
            .axes
            .iter()
            .zip(region)
            .any(|(axis, extent)| axis.name == name && matches!(extent, Extent::Value(_)))
    };
    let keep_dims = |dims: &[designspace::Dimension]| -> Vec<designspace::Dimension> {
        dims.iter().filter(|d| !pinned(&d.name)).cloned().collect()
    };

    let mut cut = designspace.clone();
    cut.variable_fonts.clear();
    cut.axes = designspace
        .axes
        .iter()
        .zip(region)
        .filter_map(|(axis, extent)| match *extent {
            Extent::Value(_) => None,
            Extent::Range { min, default, max } => {
                let mut axis = axis.clone();
                axis.minimum = Some(axis.minimum.map_or(min, |m| m.max(min)));
                axis.maximum = Some(axis.maximum.map_or(max, |m| m.min(max)));
                axis.default = default;
                if let Some(map) = axis.map.as_mut() {
                    map.retain(|m| min <= m.input && m.input <= max);
                }
                Some(axis)
            }
        })
        .collect();

    // Rule conditions are in design coordinates
    let pinned_design: Vec<(&str, f64)> = axes
        .iter()
        .zip(region)
        .filter_map(|(axis, extent)| match extent {
            Extent::Value(user) => Some((axis.name.as_str(), axis.to_design(*user))),
            Extent::Range { .. } => None,
        })
        .collect();
    for rule in cut.rules.rules.iter_mut() {
        rule.condition_sets.retain_mut(|set| {
            let mut met = true;
            set.conditions.retain(|condition| {
                let Some((_, value)) = pinned_design.iter().find(|(n, _)| *n == condition.name)
                else {
                    return true;
                };
                met &= condition.minimum.is_none_or(|min| min <= *value)
                    && condition.maximum.is_none_or(|max| *value <= max);
                false
            });
            met
        });
    }
    cut.rules
        .rules
        .retain(|rule| !rule.condition_sets.is_empty());

    cut.sources = designspace
        .sources
        .iter()
        .filter(|source| in_region(&full_user_location(&axes, designspace, &source.location)))
        .map(|source| designspace::Source {
            location: keep_dims(&source.location),
            ..source.clone()
        })
        .collect();

    cut.instances = designspace
        .instances
        .iter()
        .zip(names)
        .filter(|(instance, _)| {
            in_region(&full_user_location(&axes, designspace, &instance.location))
        })
        .map(|(instance, name)| {
            let mut cut = designspace::Instance {
                name: Some(instance.name.clone().unwrap_or_else(|| name.clone())),
                location: keep_dims(&instance.location),
                ..instance.clone()
            };
            if make_names {
                let location = full_user_location(&axes, designspace, &instance.location);
                let stat = stat_names(designspace, &location);
                if cut.postscriptfontname.is_none() && cut.stylename.is_none() {
                    cut.postscriptfontname = stat.postscript_name.clone();
                }
                cut.familyname = cut.familyname.or(stat.family_name);
                cut.stylename = cut.stylename.or(stat.style_name);
                cut.stylemapfamilyname = cut.stylemapfamilyname.or(stat.style_map_family_name);
                cut.stylemapstylename = cut
                    .stylemapstylename
                    .or(stat.style_map_style_name.map(str::to_string));
            }
            cut
        })
        .collect();

    // The variable font's lib over the document's, its public.fontInfo merged
    // into the document's, as in fontTools' splitVariableFonts
    for (key, value) in lib {
        let merged = match (key.as_str(), cut.lib.get(key), value) {
            ("public.fontInfo", Some(Value::Dictionary(root)), Value::Dictionary(own)) => {
                let mut merged = root.clone();
                merged.extend(own.clone());
                Value::Dictionary(merged)
            }
            _ => value.clone(),
        };
        cut.lib.insert(key.clone(), merged);
    }

    // The new default source takes the old one's localised family names
    if let (Ok((_, old)), Ok((new, _))) = (
        crate::source::default_master(designspace),
        crate::source::default_master(&cut),
    ) {
        cut.sources[new].localised_family_names = old.localised_family_names.clone();
    }
    Ok(cut)
}

/// The names the STAT data gives a user location, in English.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StatNames {
    /// The default source's family name
    pub(crate) family_name: Option<String>,
    /// The location label's name, else the names of the axis labels at the
    /// location that aren't elidable
    pub(crate) style_name: Option<String>,
    /// `<family>-<style>` without spaces
    pub(crate) postscript_name: Option<String>,
    /// The family and the style of the location's RIBBI regular
    pub(crate) style_map_family_name: Option<String>,
    /// `regular`, `bold`, `italic` or `bold italic`
    pub(crate) style_map_style_name: Option<&'static str>,
}

/// Whether two user coordinates are one, compared as the font stores them, so
/// a value mapped back from design space with float noise still matches.
fn same(a: f64, b: f64) -> bool {
    Fixed::from_f64(a) == Fixed::from_f64(b)
}

/// The names of a user location (a value on every axis), like fontTools'
/// `getStatNames`. Localized names aren't made.
pub(crate) fn stat_names(designspace: &DesignSpaceDocument, location: &[f64]) -> StatNames {
    let family_name = crate::source::default_master(designspace)
        .ok()
        .and_then(|(_, source)| source.familyname.clone());
    let style_name = location_label(designspace, location)
        .map(|label| label.name.clone())
        .or_else(|| {
            let labels = axis_labels(designspace, location);
            if labels.is_empty() {
                return None;
            }
            let style = labels
                .iter()
                .filter(|label| !label.elidable)
                .map(|label| label.name.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            Some(match &designspace.elided_fallback_name {
                Some(fallback) if style.is_empty() => fallback.clone(),
                _ => style,
            })
        });
    let (Some(family), Some(style)) = (&family_name, &style_name) else {
        return StatNames {
            family_name,
            style_name,
            ..Default::default()
        };
    };
    let postscript_name = Some(format!("{family}-{style}").replace(' ', ""));
    let (ribbi, regular) = ribbi_style(designspace, location);
    let regular_style = if regular.iter().zip(location).all(|(a, b)| same(*a, *b)) {
        style.clone()
    } else {
        stat_names(designspace, &regular)
            .style_name
            .unwrap_or_default()
    };
    StatNames {
        style_map_family_name: Some(format!("{family} {regular_style}").trim().to_string()),
        style_map_style_name: Some(ribbi),
        postscript_name,
        family_name,
        style_name,
    }
}

/// The document's location label at exactly this location, if any.
fn location_label<'a>(
    designspace: &'a DesignSpaceDocument,
    location: &[f64],
) -> Option<&'a designspace::LocationLabel> {
    designspace.location_labels.iter().find(|label| {
        label.location.len() == designspace.axes.len()
            && designspace.axes.iter().zip(location).all(|(axis, value)| {
                label.location.iter().any(|dim| {
                    dim.name == axis.name && dim.uservalue.is_some_and(|v| same(v, *value))
                })
            })
    })
}

/// The label of each axis at the location, axes with an explicit ordering
/// first, in that order, then the others as listed.
fn axis_labels<'a>(
    designspace: &'a DesignSpaceDocument,
    location: &[f64],
) -> Vec<&'a designspace::AxisLabel> {
    let mut axes: Vec<(&designspace::Axis, f64)> = designspace
        .axes
        .iter()
        .zip(location.iter().copied())
        .collect();
    // a stable sort: unordered axes keep their order, after the ordered ones
    axes.sort_by_key(|(axis, _)| axis.axis_ordering.map_or((1, 0), |order| (0, order)));
    axes.into_iter()
        .filter_map(|(axis, value)| {
            axis.axis_labels.iter().find(|label| {
                same(label.user_value, value)
                    || matches!(
                        (label.user_minimum, label.user_maximum),
                        (Some(min), Some(max)) if min <= value && value <= max
                    )
            })
        })
        .collect()
}

/// The RIBBI style of the location, and where its regular is, like fontTools'
/// `_getRibbiStyle`: it is bold where a `wght` label links to it from below,
/// and italic where an `ital` (else `slnt`) label links to it from nearer 0.
fn ribbi_style(designspace: &DesignSpaceDocument, location: &[f64]) -> (&'static str, Vec<f64>) {
    let mut regular = location.to_vec();
    let mut linked_from = |tags: &[&str], from_below: fn(f64, f64) -> bool| {
        let Some(index) = tags
            .iter()
            .find_map(|tag| designspace.axes.iter().position(|axis| axis.tag == *tag))
        else {
            return false;
        };
        let found = designspace.axes[index].axis_labels.iter().find(|label| {
            label.linked_user_value.is_some_and(|linked| {
                same(linked, location[index]) && from_below(label.user_value, linked)
            })
        });
        if let Some(label) = found {
            regular[index] = label.user_value;
        }
        found.is_some()
    };
    let bold = linked_from(&["wght"], |value, linked| value < linked);
    let italic = linked_from(&["ital", "slnt"], |value, linked| {
        value.abs() < linked.abs()
    });
    let style = match (bold, italic) {
        (false, false) => "regular",
        (false, true) => "italic",
        (true, false) => "bold",
        (true, true) => "bold italic",
    };
    (style, regular)
}

/// The STAT axes of a font cut to the region, like fontTools' `getStatAxes`:
/// every axis of the whole designspace, in order, with its labels inside the
/// region.
///
/// Localized label names, explicit axis ordering and the document's location
/// labels (STAT format 4) aren't modelled yet, see [`StatAxis`].
pub(crate) fn stat_axes(
    designspace: &DesignSpaceDocument,
    region: &Region,
) -> Result<Vec<StatAxis>, Error> {
    designspace
        .axes
        .iter()
        .zip(region)
        .map(|(axis, extent)| {
            let ir_axis = to_ir_axis(axis)?;
            Ok(StatAxis {
                tag: ir_axis.tag,
                name: ir_axis.ui_label_name().to_string(),
                labels: axis
                    .axis_labels
                    .iter()
                    .filter(|label| extent.contains(label.user_value))
                    .map(|label| AxisValueLabel {
                        name: label.name.clone(),
                        value: OrderedFloat(label.user_value),
                        min_value: label.user_minimum.map(OrderedFloat),
                        max_value: label.user_maximum.map(OrderedFloat),
                        linked_value: label.linked_user_value.map(OrderedFloat),
                        elidable: label.elidable,
                        older_sibling: label.older_sibling,
                    })
                    .collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(xml: &str) -> DesignSpaceDocument {
        DesignSpaceDocument::load_from_reader(xml.as_bytes()).unwrap()
    }

    const AXES: &str = r#"
  <axes>
    <axis tag="wght" name="Weight" minimum="100" maximum="900" default="400">
      <map input="100" output="20"/>
      <map input="400" output="80"/>
      <map input="900" output="200"/>
    </axis>
    <axis tag="ital" name="Italic" values="0 1" default="0"/>
    <axis tag="CASL" name="Casual" values="0 0.5 1" default="0"/>
  </axes>"#;

    fn designspace(rest: &str) -> DesignSpaceDocument {
        load(&format!(
            r#"<?xml version="1.0"?><designspace format="5.0">{AXES}{rest}</designspace>"#
        ))
    }

    #[test]
    fn implicit_fonts_are_every_combination_of_discrete_values() {
        let names: Vec<_> = variable_fonts(&designspace(""), Path::new("dir/Foo.designspace"))
            .unwrap()
            .into_iter()
            .map(|font| font.name)
            .collect();
        assert_eq!(
            names,
            [
                "Foo-VF-ital0.0-CASL0.0",
                "Foo-VF-ital0.0-CASL0.5",
                "Foo-VF-ital0.0-CASL1.0",
                "Foo-VF-ital1.0-CASL0.0",
                "Foo-VF-ital1.0-CASL0.5",
                "Foo-VF-ital1.0-CASL1.0",
            ]
        );
    }

    #[test]
    fn a_subset_range_is_clamped_to_its_axis_and_holds_its_default() {
        let doc = designspace(
            r#"<variable-fonts>
              <variable-font name="Narrow" filename="out/Narrow.ttf">
                <axis-subsets>
                  <axis-subset name="Weight" userminimum="50" usermaximum="700" userdefault="800"/>
                  <axis-subset name="Italic" uservalue="1"/>
                </axis-subsets>
              </variable-font>
            </variable-fonts>"#,
        );
        let fonts = variable_fonts(&doc, Path::new("Foo.designspace")).unwrap();
        assert_eq!(fonts.len(), 1);
        assert_eq!(fonts[0].filename.as_deref(), Some("out/Narrow.ttf"));
        assert_eq!(
            fonts[0].region,
            [
                Extent::Range {
                    min: 100.0,
                    default: 700.0,
                    max: 700.0
                },
                Extent::Value(1.0),
                // not mentioned: at its default
                Extent::Value(0.0),
            ]
        );
    }

    #[rstest::rstest]
    #[case(
        r#"<axis-subset name="Slant"/>"#,
        "its axis-subset names no axis of the designspace, \"Slant\""
    )]
    #[case(
        r#"<axis-subset name="Italic" userminimum="0"/>"#,
        "it selects a range of the discrete axis \"Italic\"; give a uservalue"
    )]
    fn a_bad_subset_is_an_error(#[case] subset: &str, #[case] reason: &str) {
        let doc = designspace(&format!(
            r#"<variable-fonts><variable-font name="Bad"><axis-subsets>{subset}</axis-subsets></variable-font></variable-fonts>"#
        ));
        let Err(Error::InvalidVariableFont { name, reason: got }) =
            variable_fonts(&doc, Path::new("Foo.designspace"))
        else {
            panic!("should be invalid");
        };
        assert_eq!((name.as_str(), got.as_str()), ("Bad", reason));
    }

    #[test]
    fn a_cut_keeps_what_is_in_the_region() {
        let doc = designspace(
            r#"<rules>
              <rule name="italic-only"><conditionset>
                <condition name="Italic" minimum="0.5" maximum="1"/>
                <condition name="Weight" minimum="100" maximum="150"/>
              </conditionset><sub name="a" with="a.ital"/></rule>
              <rule name="upright-only"><conditionset>
                <condition name="Italic" maximum="0.5"/>
              </conditionset><sub name="b" with="b.alt"/></rule>
            </rules>
            <sources>
              <source filename="R.ufo" name="R"><location><dimension name="Weight" xvalue="80"/></location></source>
              <source filename="I.ufo" name="I"><location><dimension name="Weight" xvalue="80"/><dimension name="Italic" xvalue="1"/></location></source>
              <source filename="IC.ufo" name="IC"><location><dimension name="Weight" xvalue="80"/><dimension name="Italic" xvalue="1"/><dimension name="Casual" xvalue="1"/></location></source>
            </sources>
            <instances>
              <instance familyname="Foo" stylename="Italic"><location><dimension name="Weight" uservalue="400"/><dimension name="Italic" uservalue="1"/></location></instance>
              <instance familyname="Foo" stylename="Regular"><location><dimension name="Weight" uservalue="400"/></location></instance>
            </instances>"#,
        );
        let names = ["Foo Italic".to_string(), "Foo Regular".to_string()];
        let region = around(&doc, &[400.0, 1.0, 0.0]);
        let cut = cut(&doc, &region, &Dictionary::new(), &names, false).unwrap();

        let axes: Vec<_> = cut.axes.iter().map(|axis| axis.name.as_str()).collect();
        assert_eq!(axes, ["Weight"]);
        let sources: Vec<_> = cut.sources.iter().map(|s| s.filename.as_str()).collect();
        assert_eq!(sources, ["I.ufo"]);
        assert_eq!(cut.sources[0].location.len(), 1, "Italic left the location");
        let instances: Vec<_> = cut.instances.iter().map(|i| i.name.clone()).collect();
        // named as in the whole designspace
        assert_eq!(instances, [Some("Foo Italic".to_string())]);
        // the Italic condition is met at ital=1 and drops; the other rule's
        // isn't, so it goes
        assert_eq!(cut.rules.rules.len(), 1);
        let conditions: Vec<_> = cut.rules.rules[0].condition_sets[0]
            .conditions
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(conditions, ["Weight"]);
    }

    #[test]
    fn stat_axes_are_every_axis_with_the_labels_in_reach() {
        let doc = load(
            r#"<?xml version="1.0"?><designspace format="5.0"><axes>
              <axis tag="wght" name="weight" minimum="400" maximum="700" default="400">
                <labels>
                  <label uservalue="400" name="Regular" elidable="true" linkeduservalue="700"/>
                  <label uservalue="900" name="Black"/>
                </labels>
              </axis>
              <axis tag="ital" name="italic" values="0 1" default="0">
                <labels>
                  <label uservalue="0" name="Upright" elidable="true" linkeduservalue="1"/>
                  <label uservalue="1" name="Italic"/>
                </labels>
              </axis>
            </axes></designspace>"#,
        );
        let region = around(&doc, &[400.0, 1.0]);
        let stat = stat_axes(&doc, &region).unwrap();
        let summary: Vec<_> = stat
            .iter()
            .map(|axis| {
                (
                    axis.name.as_str(),
                    axis.labels
                        .iter()
                        .map(|l| l.name.as_str())
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        // fontTools' registered axis names; the Black label is outside wght
        assert_eq!(
            summary,
            [("Weight", vec!["Regular"]), ("Italic", vec!["Italic"])]
        );
    }

    /// fontTools' getStatNames for Baskervville's labels, at each instance
    #[test]
    fn stat_names_are_those_fonttools_makes() {
        let doc = load(
            r#"<?xml version="1.0"?><designspace format="5.0">
            <axes elidedfallbackname="Regular">
              <axis tag="wght" name="weight" minimum="400" maximum="700" default="400">
                <map input="400" output="85"/><map input="500" output="102"/>
                <map input="600" output="120"/><map input="700" output="155"/>
                <labels>
                  <label uservalue="400" name="Regular" elidable="true" linkeduservalue="700"/>
                  <label uservalue="500" name="Medium"/>
                  <label uservalue="600" name="SemiBold"/>
                  <label uservalue="700" name="Bold"/>
                </labels>
              </axis>
              <axis tag="ital" name="italic" values="0 1" default="0">
                <labels>
                  <label uservalue="0" name="Upright" elidable="true" linkeduservalue="1"/>
                  <label uservalue="1" name="Italic"/>
                </labels>
              </axis>
            </axes>
            <sources>
              <source filename="R.ufo" familyname="Baskervville" stylename="Regular"><location><dimension name="weight" xvalue="85"/><dimension name="italic" xvalue="0"/></location></source>
            </sources></designspace>"#,
        );
        let names: Vec<_> = [
            (400.0, 0.0),
            (500.0, 0.0),
            (700.0, 0.0),
            (400.0, 1.0),
            (600.0, 1.0),
            (700.0, 1.0),
        ]
        .iter()
        .map(|(wght, ital)| {
            let names = stat_names(&doc, &[*wght, *ital]);
            (
                names.style_name.unwrap(),
                names.postscript_name.unwrap(),
                names.style_map_family_name.unwrap(),
                names.style_map_style_name.unwrap(),
            )
        })
        .collect();
        let expected = [
            (
                "Regular",
                "Baskervville-Regular",
                "Baskervville Regular",
                "regular",
            ),
            (
                "Medium",
                "Baskervville-Medium",
                "Baskervville Medium",
                "regular",
            ),
            ("Bold", "Baskervville-Bold", "Baskervville Regular", "bold"),
            (
                "Italic",
                "Baskervville-Italic",
                "Baskervville Regular",
                "italic",
            ),
            (
                "SemiBold Italic",
                "Baskervville-SemiBoldItalic",
                "Baskervville SemiBold",
                "italic",
            ),
            (
                "Bold Italic",
                "Baskervville-BoldItalic",
                "Baskervville Regular",
                "bold italic",
            ),
        ]
        .map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), d));
        assert_eq!(names, expected);
        // without labels there are no names to make
        let bare = load(
            r#"<?xml version="1.0"?><designspace format="5.0"><axes>
              <axis tag="wght" name="Weight" minimum="400" maximum="700" default="400"/>
            </axes><sources><source filename="R.ufo" familyname="Foo"><location><dimension name="Weight" xvalue="400"/></location></source></sources></designspace>"#,
        );
        let names = stat_names(&bare, &[700.0]);
        assert_eq!((names.style_name, names.style_map_style_name), (None, None));
    }

    #[test]
    fn floats_are_named_as_python_writes_them() {
        assert_eq!(python_float(0.0), "0.0");
        assert_eq!(python_float(1.0), "1.0");
        assert_eq!(python_float(0.5), "0.5");
        assert_eq!(python_float(-12.25), "-12.25");
        assert_eq!(python_float(100.0), "100.0");
    }

    #[test]
    fn the_whole_designspace_is_no_cut() {
        let doc = load(
            r#"<?xml version="1.0"?><designspace format="5.0"><axes>
              <axis tag="wght" name="Weight" minimum="400" maximum="700" default="400"/>
            </axes></designspace>"#,
        );
        let fonts = variable_fonts(&doc, Path::new("Foo.designspace")).unwrap();
        assert_eq!(fonts.len(), 1);
        assert!(is_whole(&doc, &fonts[0].region));
        assert!(!is_whole(
            &designspace(""),
            &around(&designspace(""), &[400.0, 0.0, 0.0])
        ));
    }
}
