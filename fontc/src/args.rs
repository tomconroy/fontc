//! Command line arguments

use std::path::PathBuf;

use clap::{ArgAction, Parser};
use fontc::{DisableFlags, Input, Options, SourceOptions};
use fontir::orchestration::Flags;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};

use crate::Error;

/// What font can we build for you today?
#[derive(Serialize, Deserialize, Parser, Debug, Clone, PartialEq)]
#[command(version = fontc::version())]
pub struct Args {
    /// A designspace, ufo, or glyphs file
    #[arg(
        conflicts_with = "source",
        required_unless_present("source"),
        required_unless_present("verbose_version")
    )]
    pub input_source: Option<PathBuf>,

    /// DEPRECATED: old name for positional input file
    #[arg(short, long)]
    source: Option<PathBuf>,

    /// Output file name (default: build/font.ttf)
    #[arg(short, long)]
    pub output_file: Option<PathBuf>,

    /// Whether to write additional debug files to disk.
    #[arg(long, default_value = "false")]
    pub emit_debug: bool,

    /// In cases where a source glyph uses a mixture of components and contours, convert
    /// all the components to contours.
    #[arg(long, default_value = "true", action = ArgAction::Set)]
    pub prefer_simple_glyphs: bool,

    /// Flatten nested components to reference only simple (contour) glyphs.
    ///
    /// Omit to use source default; use =true or =false to override.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub flatten_components: Option<bool>,

    /// Erase open corners (Glyphs-native feature).
    ///
    /// Omit to use source default; use =true or =false to override.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub erase_open_corners: Option<bool>,

    /// Propagate anchors from components to composites.
    ///
    /// Omit to use source default; use =true or =false to override.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub propagate_anchors: Option<bool>,

    /// Whether all components with a non-identity 2x2 transform will be converted to outlines.
    // Named to match the ufo2ft flag as suggested in <https://github.com/googlefonts/fontc/pull/480#discussion_r1343801553>
    #[arg(long, default_value = "false")]
    pub decompose_transformed_components: bool,

    /// Whether to decompose all components (superseding the above two flags).
    #[arg(long, default_value = "false")]
    pub decompose_components: bool,

    /// Emit variable composites as a VARC table instead of decomposing them.
    #[arg(long, default_value = "false")]
    pub emit_varc_table: bool,

    /// Whether to output timing data in Chrome trace format (written to trace.json in build dir).
    ///
    /// The generated JSON file can be viewed at https://ui.perfetto.dev/.
    #[arg(long, default_value = "false")]
    pub emit_timing: bool,

    /// Working directory for the build process.
    #[arg(short, long, default_value = "build")]
    pub build_dir: PathBuf,

    /// Glyph names must match this regex to be processed
    #[arg(short, long, default_value = None, value_parser = ValidatedRegex::parse)]
    pub glyph_name_filter: Option<ValidatedRegex>,

    /// Set to skip compilation of OpenType Layout features
    #[arg(long, default_value = "false")]
    pub skip_features: bool,

    /// Emit a Debg table with source-level lookup debug info
    #[arg(long, default_value = "false")]
    pub emit_lookup_debug_info: bool,

    /// Whether to keep the original glyph contour direction (TTF only).
    ///
    /// TrueType contours are recommended to follow clockwise orientation;
    /// By default, we assume the source were drawn in counter-clockwise direction
    /// as in PostScript outlines, and we flip the direction.
    // Named to match fontmake's homonymous flag:
    // https://github.com/googlefonts/fontmake/blob/6a8b2907/Lib/fontmake/__main__.py#L443
    #[arg(long, default_value = "false")]
    pub keep_direction: bool,

    /// Don't remove overlaps from a static font's glyphs.
    ///
    /// By default, a font with no variations — a single-master source, or an
    /// --instance — has each glyph's overlapping contours merged into one
    /// outline, the way fontmake does for static fonts. Variable fonts always
    /// keep their overlaps.
    // Named to match fontmake's homonymous flag:
    // https://github.com/googlefonts/fontmake/blob/6a8b2907/Lib/fontmake/__main__.py#L426
    #[arg(long, default_value = "false")]
    pub keep_overlaps: bool,

    /// Build the static instance with this name
    ///
    /// Like fontmake's -i, but matched exactly, not as a regex. For a Glyphs
    /// source it is the full name ("{family} {style}"); for a designspace it
    /// is the instance's name attribute, else its "{family} {style}", the
    /// family defaulting to the default source's, as fontmake names it.
    ///
    /// When several instances have the name (one design listed once per
    /// export), the first is built. A style name that several families share
    /// selects nothing on a source without axes; give the full name.
    ///
    /// An instance on a master is built from that master alone. One between
    /// masters is interpolated from the whole source. A bare style name
    /// ("Bold") or a user-space location ("wght=700,wdth=87.5", axes left out
    /// taking their default) is interpolated too.
    #[arg(long, value_name = "NAME")]
    pub instance: Option<String>,

    /// Build the variable font with this name (designspace sources only)
    ///
    /// A designspace defines one variable font per <variable-font> element,
    /// or, without a <variable-fonts> element, one per combination of
    /// discrete axis values, named as fontTools names them
    /// ("MyFont-VF-ital1.0"; "MyFont-VF" when there are no discrete axes).
    /// A source that defines several needs this; --list-variable-fonts lists
    /// them. An axis the font holds at one value leaves fvar and stays in
    /// STAT, as fontmake builds it.
    #[arg(long, value_name = "NAME", conflicts_with = "instance")]
    #[serde(default)]
    pub variable_font: Option<String>,

    /// Print the variable fonts the source defines, as a JSON array of
    /// {"name", "filename"} objects, and exit without compiling
    #[arg(long, default_value = "false")]
    #[serde(default)]
    pub list_variable_fonts: bool,

    /// Custom GlyphData XML file with glyph info (production name, category,
    /// subCategory, etc.). Can be used more than once, later files taking
    /// precedence (for Glyphs sources only).
    // Named to match fontmake's homonymous flag
    #[arg(long, value_name = "GLYPHDATA")]
    #[serde(default)]
    pub glyph_data: Vec<PathBuf>,

    /// Don't rename glyphs with production names
    // Named to match fontmake's homonymous flag:
    // https://github.com/googlefonts/fontmake/blob/6a8b2907/Lib/fontmake/__main__.py#L602
    #[arg(long, default_value = "false")]
    pub no_production_names: bool,

    /// Print verbose version information for debugging
    // Includes fontc git commit, rustc host triple, rustc version and channel, llvm version,
    // cargo profile, and cargo optimization level.
    #[arg(long = "vv", default_value = "false")]
    pub verbose_version: bool,

    /// Set the log level, either globally or per module. Defaults to warn.
    ///
    /// See <https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#directives> for format.
    #[arg(long)]
    pub log: Option<String>,

    /// The type of outlines to compile: quadratic (glyf, a .ttf) or cubic
    /// (CFF, a .otf).
    ///
    /// CFF output is currently limited to static (single-master) sources,
    /// and implies --decompose-components since CFF has no composites.
    // Named for fontmake's -o/--output {ttf,otf}, which clashes with our -o
    #[arg(long, value_enum, default_value_t)]
    pub flavor: Flavor,
}

/// Which outline format the compiled font uses.
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Flavor {
    /// TrueType (quadratic) outlines in a glyf table
    #[default]
    Ttf,
    /// PostScript (cubic) outlines in a CFF table
    Otf,
}

/// A wrapper around a validated regex string
///
/// This is a wrapper because the Regex type itself does not implement PartialEq or
/// the serde traits, which we require.
#[derive(Clone, Debug)]
pub struct ValidatedRegex(Regex);

impl Args {
    /// Collect various relevant flags into a [`Flags`] object.
    pub fn flags(&self) -> Flags {
        let mut flags = Flags::default();

        flags.set(Flags::PREFER_SIMPLE_GLYPHS, self.prefer_simple_glyphs);

        // Tri-state flags: Some(true) enables here; Some(false) handled by flags_to_disable()
        if self.flatten_components == Some(true) {
            flags.set(Flags::FLATTEN_COMPONENTS, true);
        }
        if self.erase_open_corners == Some(true) {
            flags.set(Flags::ERASE_OPEN_CORNERS, true);
        }
        if self.propagate_anchors == Some(true) {
            flags.set(Flags::PROPAGATE_ANCHORS, true);
        }

        flags.set(
            Flags::DECOMPOSE_TRANSFORMED_COMPONENTS,
            self.decompose_transformed_components,
        );
        flags.set(Flags::DECOMPOSE_COMPONENTS, self.decompose_components);
        flags.set(Flags::EMIT_VARC_TABLE, self.emit_varc_table);
        flags.set(Flags::KEEP_DIRECTION, self.keep_direction);
        // only takes effect if the font turns out static, which isn't known
        // until the source has been read
        flags.set(Flags::REMOVE_OVERLAPS, !self.keep_overlaps);
        flags.set(Flags::PRODUCTION_NAMES, !self.no_production_names);

        if self.flavor == Flavor::Otf {
            // CFF has no composite glyphs
            flags.set(Flags::CFF_OUTLINES | Flags::DECOMPOSE_COMPONENTS, true);
        }

        flags
    }

    /// Returns flags that should be explicitly disabled, overriding source defaults.
    ///
    /// Tri-state flags use this logic:
    /// - `None` = use source default
    /// - `Some(true)` = force enable (handled in `flags()`)
    /// - `Some(false)` = force disable (returned here)
    pub fn flags_to_disable(&self) -> DisableFlags {
        let mut disable = Flags::empty();
        if self.flatten_components == Some(false) {
            disable.set(Flags::FLATTEN_COMPONENTS, true);
        }
        if self.erase_open_corners == Some(false) {
            disable.set(Flags::ERASE_OPEN_CORNERS, true);
        }
        if self.propagate_anchors == Some(false) {
            disable.set(Flags::PROPAGATE_ANCHORS, true);
        }
        disable.into()
    }

    /// The input source to compile.
    pub fn source(&self) -> Result<Input, Error> {
        // safe to unwrap because clap ensures that the input_source is
        // required_unless_present("source")
        let path = self
            .source
            .as_ref()
            .unwrap_or_else(|| self.input_source.as_ref().unwrap());
        Input::try_from(path.as_path())
    }

    pub fn source_options(&self) -> SourceOptions {
        SourceOptions {
            instance: self.instance.clone(),
            variable_font: self.variable_font.clone(),
            around_instance: None,
            glyph_data: self.glyph_data.clone(),
        }
    }

    /// Returns the trace path if timing output is enabled.
    pub fn trace_path(&self) -> Option<PathBuf> {
        self.emit_timing.then(|| self.build_dir.join("trace.json"))
    }
}

impl ValidatedRegex {
    /// Create a new regex from a raw string.
    ///
    /// We use a string as the error type because this is mainly
    /// designed to be used with clap.
    pub fn parse(s: &str) -> Result<Self, String> {
        Regex::new(s).map_err(|e| e.to_string()).map(ValidatedRegex)
    }
}

impl PartialEq for ValidatedRegex {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl<'de> Deserialize<'de> for ValidatedRegex {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Regex::new(&s)
            .map_err(|e| serde::de::Error::custom(format!("invalid regex: '{e}'")))
            .map(ValidatedRegex)
    }
}

impl Serialize for ValidatedRegex {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.as_str().serialize(serializer)
    }
}

impl TryInto<Options> for Args {
    type Error = Error;

    fn try_into(self) -> Result<Options, Self::Error> {
        let flags = self.flags();
        let flags_to_disable = self.flags_to_disable();
        let debug_dir = self.emit_debug.then(|| self.build_dir.join("debug/"));
        Ok(Options {
            flags,
            flags_to_disable,
            skip_features: self.skip_features,
            compile_debg: self.emit_lookup_debug_info,
            output_file: self.output_file.or_else(|| {
                Some(self.build_dir.join(match self.flavor {
                    Flavor::Ttf => "font.ttf",
                    Flavor::Otf => "font.otf",
                }))
            }),
            debug_dir,
            // decided once the source has been asked for the instance, see
            // fontc::run
            instance: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser;
    use fontdrasil::coords::{UserCoord, UserLocation};
    use fontir::{instance::InstanceSpec, orchestration::Flags};
    use write_fonts::types::Tag;

    use crate::args::Args;

    fn parse(args: &[&str]) -> Args {
        let mut argv = vec!["program", "dont.care.designspace"];
        argv.extend_from_slice(args);
        Args::parse_from(argv)
    }

    #[test]
    fn variable_font_is_a_source_option() {
        assert_eq!(parse(&[]).source_options().variable_font, None);
        assert_eq!(
            parse(&["--variable-font", "MyFontVF-Italic"])
                .source_options()
                .variable_font
                .as_deref(),
            Some("MyFontVF-Italic")
        );
        assert!(parse(&["--list-variable-fonts"]).list_variable_fonts);
    }

    #[test]
    fn variable_font_and_instance_exclude_each_other() {
        let err = Args::try_parse_from([
            "program",
            "dont.care.designspace",
            "--variable-font",
            "MyFontVF",
            "--instance",
            "Bold",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn instance_defaults_to_none() {
        assert_eq!(parse(&[]).instance, None);
        assert_eq!(
            parse(&["--instance", "Example Bold"]).instance.as_deref(),
            Some("Example Bold")
        );
    }

    #[test]
    fn instance_by_style_name() {
        assert_eq!(
            spec("Bold Condensed"),
            Some(InstanceSpec::Named("Bold Condensed".to_string()))
        );
    }

    #[test]
    fn instance_by_user_location() {
        let expected: UserLocation = vec![
            (Tag::new(b"wght"), UserCoord::new(700.0)),
            (Tag::new(b"wdth"), UserCoord::new(87.5)),
        ]
        .into();
        assert_eq!(
            spec("wght=700,wdth=87.5"),
            Some(InstanceSpec::Location(expected))
        );
    }

    #[test]
    fn instance_tolerates_whitespace_and_short_tags() {
        let expected: UserLocation = vec![(Tag::new(b"XX  "), UserCoord::new(-1.0))].into();
        assert_eq!(spec(" XX = -1 "), Some(InstanceSpec::Location(expected)));
    }

    /// The value is user space, so it may be negative or fractional; a *name*
    /// is anything without an '='.
    #[test]
    fn instance_name_can_look_like_almost_anything() {
        assert_eq!(
            spec("12 Point"),
            Some(InstanceSpec::Named("12 Point".to_string()))
        );
    }

    /// What fontc::run makes of an --instance the source doesn't offer
    fn spec(spec: &str) -> Option<InstanceSpec> {
        spec.parse().ok()
    }

    fn instance_error(spec: &str) -> String {
        spec.parse::<InstanceSpec>()
            .expect_err("'{spec}' should not parse")
            .to_string()
    }

    #[test]
    fn instance_rejects_empty() {
        assert!(
            instance_error("").contains("must be a style name or an axis position"),
            "{}",
            instance_error("")
        );
    }

    #[test]
    fn instance_rejects_a_long_tag() {
        assert!(
            instance_error("weight=700").contains("'weight' is not an axis tag"),
            "{}",
            instance_error("weight=700")
        );
    }

    #[test]
    fn instance_rejects_a_missing_tag() {
        assert!(
            instance_error("=700").contains("'' is not an axis tag"),
            "{}",
            instance_error("=700")
        );
    }

    #[test]
    fn instance_rejects_a_non_numeric_position() {
        assert!(
            instance_error("wght=heavy").contains("'heavy' is not a position on axis 'wght'"),
            "{}",
            instance_error("wght=heavy")
        );
        assert!(
            instance_error("wght=").contains("'' is not a position on axis 'wght'"),
            "{}",
            instance_error("wght=")
        );
        assert!(
            instance_error("wght=inf").contains("is not a position"),
            "{}",
            instance_error("wght=inf")
        );
    }

    #[test]
    fn instance_rejects_a_term_that_is_not_a_position() {
        // one term has an '=' so the whole thing is a location, and then
        // 'wdth' on its own is not a position
        assert!(
            instance_error("wght=700,wdth").contains("'wdth' is not 'axis=position'"),
            "{}",
            instance_error("wght=700,wdth")
        );
    }

    #[test]
    fn instance_rejects_a_repeated_axis() {
        assert!(
            instance_error("wght=700,wght=800").contains("axis 'wght' is given more than once"),
            "{}",
            instance_error("wght=700,wght=800")
        );
    }

    fn flags(args: &[&str]) -> Flags {
        parse(args).flags()
    }

    #[test]
    fn overlaps_are_removed_by_default() {
        // whether that does anything is up to the font: a static one (an
        // instance, or a single-master source) loses its overlaps, a variable
        // one keeps them
        assert!(flags(&[]).contains(Flags::REMOVE_OVERLAPS));
        assert!(flags(&["--instance", "Bold"]).contains(Flags::REMOVE_OVERLAPS));
        assert!(flags(&["--instance", "Bold", "--flavor", "otf"]).contains(Flags::REMOVE_OVERLAPS));
    }

    #[test]
    fn keep_overlaps_keeps_them() {
        assert!(!flags(&["--keep-overlaps"]).contains(Flags::REMOVE_OVERLAPS));
        assert!(
            !flags(&["--instance", "Bold", "--keep-overlaps"]).contains(Flags::REMOVE_OVERLAPS)
        );
    }

    // It's awkward to get the Flags::default values into #[arg] so test for consistency
    #[test]
    fn arg_default_matches_flags_default() {
        let arg_default = Args::parse_from(vec!["program", "--source", "dont.care"]).flags();
        let flags_default = Flags::default();
        assert_eq!(
            flags_default.bits(),
            arg_default.bits(),
            "mismatch in defaults. flags_default: {:#032b}. args_default: {:#032b}",
            flags_default.bits(),
            arg_default.bits(),
        );
    }

    #[test]
    fn glyph_data_is_repeatable_and_ordered() {
        let args = Args::parse_from(vec![
            "program",
            "font.glyphs",
            "--glyph-data",
            "a.xml",
            "--glyph-data",
            "b.xml",
        ]);
        assert_eq!(
            args.glyph_data,
            vec![PathBuf::from("a.xml"), PathBuf::from("b.xml")]
        );
    }
}
