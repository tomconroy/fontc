//! A font compiler with aspirations of being fast and safe.

mod error;
mod instance;
#[cfg(not(feature = "rayon"))]
mod norayon;
mod version;
pub mod work;
mod workload;

pub use error::Error;

pub use fontir::instance::InstanceSpec; // Re-export for library users
pub use fontir::orchestration::Flags; // Re-export for library users
use fontra2fontir::source::FontraIrSource;
use glyphs2fontir::source::GlyphsIrSource;
pub use ufo2fontir::source::VariableFont;
use ufo2fontir::source::{DesignSpaceIrSource, Selection, is_ufo_json};
use workload::Workload;

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use fontir::{orchestration::Context as FeContext, source::Source};

use fontbe::orchestration::Context as BeContext;

use log::debug;

/// The input source for the font compiler.
///
/// This allows us to load a font source in a variety of formats, and also
/// from a variety of sources (on disk or in memory).
#[derive(Debug, Clone)]
pub enum Input {
    DesignSpacePath(PathBuf),
    GlyphsPath(PathBuf),
    FontraPath(PathBuf),
    GlyphsMemory(String),
}

impl Input {
    pub fn new(path: &Path) -> Result<Self, Error> {
        if !path.exists() {
            return Err(Error::FileExpected(path.to_path_buf()));
        }
        let ext = path
            .extension()
            .and_then(OsStr::to_str)
            .ok_or_else(|| Error::UnrecognizedSource(path.to_path_buf()))?;
        match ext {
            "designspace" => Ok(Input::DesignSpacePath(path.to_path_buf())),
            "ufo" | "ufoz" => Ok(Input::DesignSpacePath(path.to_path_buf())),
            "json" if is_ufo_json(path) => Ok(Input::DesignSpacePath(path.to_path_buf())),
            "glyphs" => Ok(Input::GlyphsPath(path.to_path_buf())),
            "glyphspackage" => Ok(Input::GlyphsPath(path.to_path_buf())),
            "fontra" => Ok(Input::FontraPath(path.to_path_buf())),
            _ => Err(Error::UnrecognizedSource(path.to_path_buf())),
        }
    }

    /// Creates a new input from a Glyphs source in memory
    pub fn from_glyphs(source: String) -> Self {
        Input::GlyphsMemory(source)
    }

    /// Creates the implementation of [`Source`] to feed to fontir.
    ///
    /// For a designspace the instance name is the instance's `name` attribute,
    /// else its `"{family} {style}"`, the family defaulting to the default
    /// source's; the instance must sit on a source.
    /// Selecting an instance of any other source is an error, and so is custom
    /// glyph data (like fontmake's `--glyph-data`) for anything but a Glyphs
    /// source on disk.
    #[tracing::instrument(skip_all)]
    pub fn create_source(&self, options: &SourceOptions) -> Result<Box<dyn Source>, Error> {
        let instance = options.instance.as_deref();
        if (options.variable_font.is_some() || options.around_instance.is_some())
            && !matches!(self, Input::DesignSpacePath(_))
        {
            return Err(Error::VariableFontUnsupported);
        }
        if instance.is_some()
            && !matches!(
                self,
                Input::DesignSpacePath(_) | Input::GlyphsPath(_) | Input::GlyphsMemory(_)
            )
        {
            return Err(Error::InstanceUnsupported);
        }
        if !options.glyph_data.is_empty() && !matches!(self, Input::GlyphsPath(_)) {
            return Err(Error::GlyphDataRequiresGlyphsSource);
        }
        match self {
            Input::DesignSpacePath(path) => Ok(Box::new(DesignSpaceIrSource::with_selection(
                path,
                Selection {
                    instance,
                    variable_font: options.variable_font.as_deref(),
                    around_instance: options.around_instance.as_deref(),
                },
            )?)),
            Input::GlyphsPath(path) => Ok(Box::new(GlyphsIrSource::new(
                path,
                instance,
                &options.glyph_data,
            )?)),
            Input::FontraPath(path) => Ok(Box::new(FontraIrSource::new(path)?)),
            Input::GlyphsMemory(source) => {
                Ok(Box::new(GlyphsIrSource::new_from_memory(source, instance)?))
            }
        }
    }

    /// The names of the static instances the source offers.
    ///
    /// They are what [`SourceOptions::instance`] can request, see
    /// [`Source::instances`].
    pub fn instances(&self) -> Result<Vec<String>, Error> {
        match self {
            // read straight from the document, which may define several
            // variable fonts and so build none without a selection
            Input::DesignSpacePath(path) => {
                Ok(ufo2fontir::source::designspace_instance_names(path)?)
            }
            _ => Ok(self.create_source(&SourceOptions::default())?.instances()),
        }
    }

    /// The variable fonts the source defines, which
    /// [`SourceOptions::variable_font`] selects from.
    ///
    /// A designspace's `<variable-font>` elements, or, when it has none, one
    /// font per combination of discrete axis values, named as fontTools names
    /// them (`MyFont-VF-ital0.0`; `MyFont-VF` when there are no discrete
    /// axes). Only a designspace or UFO defines them.
    pub fn variable_fonts(&self) -> Result<Vec<VariableFont>, Error> {
        match self {
            Input::DesignSpacePath(path) => Ok(ufo2fontir::source::variable_fonts(path)?),
            _ => Err(Error::VariableFontUnsupported),
        }
    }
}

impl TryFrom<&Path> for Input {
    type Error = Error;

    fn try_from(path: &Path) -> Result<Self, Self::Error> {
        Input::new(path)
    }
}

/// Flags to explicitly disable, overriding source defaults.
///
/// Defaults to empty (no flags disabled).
#[derive(Debug, Clone, Copy)]
pub struct DisableFlags(Flags);

impl Default for DisableFlags {
    fn default() -> Self {
        DisableFlags(Flags::empty())
    }
}

impl DisableFlags {
    /// Returns an empty set of flags to disable.
    pub fn empty() -> Self {
        DisableFlags(Flags::empty())
    }

    /// Returns true if no flags are set to be disabled.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Flags> for DisableFlags {
    fn from(flags: Flags) -> Self {
        DisableFlags(flags)
    }
}

impl std::ops::Not for DisableFlags {
    type Output = Flags;

    fn not(self) -> Flags {
        !self.0
    }
}

/// The canonical fontc version string (e.g. `0.6.1-dev.394+gd62ba016.dirty`),
/// reported by `--version`/`--vv` and stamped into the `name` table of every
/// font fontc builds. See the `version` module and
/// <https://github.com/googlefonts/fontc/issues/2048>.
pub fn version() -> String {
    crate::version::version_string(
        option_env!("VERGEN_GIT_DESCRIBE").unwrap_or_default(),
        env!("CARGO_PKG_VERSION"),
    )
}

/// Options for reading the source, used when it's created, as opposed to
/// compiling it, which is [`Options`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SourceOptions {
    /// Build the static instance with this name.
    ///
    /// Like fontmake's `-i`, but matched exactly, not as a regex: for a Glyphs
    /// source the instance's full name, `"{family} {name}"`; for a designspace
    /// the instance's `name` attribute, else its `"{family} {style}"`.
    pub instance: Option<String>,
    /// Build the variable font with this name (designspace sources only).
    ///
    /// A designspace with discrete axes, or a `<variable-fonts>` element,
    /// can define several, see [`Input::variable_fonts`]; without a name, a
    /// source that defines more than one is an error that lists them.
    pub variable_font: Option<String>,
    /// Read only the interpolable part of a designspace that this instance
    /// (or user location) is in: its sources at the instance's discrete
    /// location. This is the whole source an instance between masters is
    /// interpolated from; set by [`run`] itself.
    pub around_instance: Option<String>,
    /// User-provided GlyphData XML files, applied in order, later ones taking
    /// precedence (Glyphs sources only).
    pub glyph_data: Vec<PathBuf>,
}

/// Options for font compilation.
///
/// Configures how the font is compiled (flags, output paths, etc.)
/// but not *what* is compiled (that's the [`Input`] or [`Source`]).
#[derive(Debug, Default)]
pub struct Options {
    pub flags: Flags,
    /// Flags to explicitly disable, overriding source defaults (tri-state).
    pub flags_to_disable: DisableFlags,
    pub skip_features: bool,
    pub compile_debg: bool,
    pub output_file: Option<PathBuf>,
    pub debug_dir: Option<PathBuf>,
    /// Compile one static instance of a variable source instead of the
    /// variable font.
    ///
    /// Resolved against the source's axes and named instances once the
    /// frontend has run; see the private `instance` module.
    pub instance: Option<InstanceSpec>,
}

/// Run the compiler with the provided input, source options and options.
///
/// This is the main entry point for the fontc command line utility.
///
/// # Errors
///
/// Returns [`Error::NoOutputFile`] if `options.output_file` is `None`.
#[cfg(feature = "cli")]
#[tracing::instrument(skip_all)]
pub fn run(input: Input, source_options: &SourceOptions, options: Options) -> Result<(), Error> {
    if options.output_file.is_none() {
        return Err(Error::NoOutputFile);
    }

    let (source, options) = create_source_or_pin(&input, source_options, options)?;

    let (_fe_root, be_root) = generate_font_internal(source, &options)?;

    // At long last!
    write_font_file(&options, &be_root)
}

/// Create the source, selecting the requested instance if there is one.
///
/// The frontend builds an instance it can take from one master, see
/// [`Input::create_source`]. What it can't select is still built:
///
/// * a style name that only one instance has stands for that instance (or
///   only one full name: copies of one instance count once);
/// * an instance between masters, or a location (`wght=700`), is interpolated:
///   the whole source is read and its IR is pinned there, see the private
///   `instance` module.
///
/// A source where nothing varies has nothing to interpolate, so there a name
/// the frontend can't select is an error: the frontend's, or, for a style name
/// several families share, one listing their full names.
fn create_source_or_pin(
    input: &Input,
    source_options: &SourceOptions,
    mut options: Options,
) -> Result<(Box<dyn Source>, Options), Error> {
    let cant_select = match input.create_source(source_options) {
        Ok(source) => return Ok((source, options)),
        Err(e) => e,
    };
    let (Some(requested), None, Error::FontIrError(fontir::error::Error::InvalidInstance { .. })) = (
        source_options.instance.as_deref(),
        &options.instance,
        &cant_select,
    ) else {
        return Err(cant_select);
    };
    let Ok(spec) = requested.parse::<InstanceSpec>() else {
        return Err(cant_select);
    };
    // the whole source is the part the instance is in: a designspace's sources
    // at its discrete location
    let whole_source = input.create_source(&SourceOptions {
        instance: None,
        around_instance: matches!(input, Input::DesignSpacePath(_)).then(|| requested.to_string()),
        ..source_options.clone()
    })?;

    // the instances that have this style name, each full name once: a source
    // that lists one design once per export still has only one to offer
    let listed = whole_source.instances();
    let mut styled: Vec<&String> = Vec::new();
    for (style, name) in whole_source.instance_style_names().iter().zip(&listed) {
        if style == requested && !styled.contains(&name) {
            styled.push(name);
        }
    }
    let static_named = !whole_source.has_variable_axes() && matches!(spec, InstanceSpec::Named(_));
    if let ([name], false) = (styled.as_slice(), listed.iter().any(|n| n == requested)) {
        let by_name = SourceOptions {
            instance: Some(name.to_string()),
            ..source_options.clone()
        };
        match input.create_source(&by_name) {
            Ok(source) => return Ok((source, options)),
            Err(e @ Error::FontIrError(fontir::error::Error::InvalidInstance { .. }))
                if static_named =>
            {
                return Err(e);
            }
            Err(Error::FontIrError(fontir::error::Error::InvalidInstance { reason, .. })) => {
                log::info!("Interpolating \"{name}\": {reason}");
            }
            Err(e) => return Err(e),
        }
    } else if static_named {
        // Nothing varies, so there is nothing to interpolate: every instance
        // is built from the one master, by the frontend, and its answer
        // stands. A style name that several families share names none of them.
        return Err(if styled.len() > 1 {
            Error::AmbiguousInstance {
                requested: requested.to_string(),
                candidates: styled
                    .iter()
                    .map(|name| format!("\"{name}\""))
                    .collect::<Vec<_>>()
                    .join(", "),
            }
        } else {
            cant_select
        });
    } else {
        log::info!("{cant_select}; interpolating \"{requested}\" from the whole source");
    }
    options.instance = Some(spec);
    Ok((whole_source, options))
}

/// Merges CLI flags with source-derived compilation flags.
///
/// Flags are enabled if set in `options.flags` OR in `source.compilation_flags()`,
/// then explicitly disabled flags are removed.
///
/// See <https://github.com/googlefonts/fontc/issues/1701>
fn merge_compilation_flags(options: &Options, source: &dyn Source) -> Flags {
    (options.flags | source.compilation_flags()) & !options.flags_to_disable
}

/// Run and return an OpenType font
///
/// This is the library entry point to fontc.
/// The font is returned as bytes and `output_file` is ignored.
pub fn generate_font(source: Box<dyn Source>, options: Options) -> Result<Vec<u8>, Error> {
    let (_fe_root, be_root) = generate_font_internal(source, &options)?;
    Ok(be_root.font.get().to_vec())
}

fn generate_font_internal(
    source: Box<dyn Source>,
    options: &Options,
) -> Result<(FeContext, BeContext), Error> {
    debug!("Running with options {options:#?}");
    init_paths(options)?;

    let flags = merge_compilation_flags(options, &*source);

    let workload = Workload::new(
        source,
        options.skip_features,
        flags,
        options.instance.clone(),
    )?;
    let fe_root = FeContext::new_root_for_instance(flags, options.instance.clone());
    let be_root = BeContext::new_root(
        flags,
        Some(version().into()),
        options.debug_dir.clone(),
        options.compile_debg,
        &fe_root,
    );
    workload.exec(&fe_root, &be_root)?;
    Ok((fe_root, be_root))
}

pub fn require_dir(dir: &Path) -> Result<(), Error> {
    // skip empty paths
    if dir == Path::new("") {
        return Ok(());
    }
    if dir.exists() && !dir.is_dir() {
        return Err(Error::ExpectedDirectory(dir.to_owned()));
    }
    if !dir.exists() {
        debug!("require_dir {dir:?}, creating");
        fs::create_dir_all(dir).map_err(|source| Error::FileIo {
            path: dir.to_owned(),
            source,
        })?;
    } else {
        debug!("require_dir {dir:?}, already exists, nop");
    }
    Ok(())
}

pub fn init_paths(options: &Options) -> Result<(), Error> {
    // create the output file's parent directory if it doesn't exist
    if let Some(output_file) = options.output_file.as_ref()
        && let Some(parent) = output_file.parent()
    {
        require_dir(parent)?;
    }

    if let Some(debug_dir) = options.debug_dir.as_ref() {
        require_dir(debug_dir)?;
    }
    Ok(())
}

#[tracing::instrument(skip_all)]
pub fn write_font_file(options: &Options, be_context: &BeContext) -> Result<(), Error> {
    // Not much to do if no output file is desired
    let Some(output_file) = options.output_file.as_ref() else {
        return Ok(());
    };
    fs::write(output_file, &*be_context.font.get()).map_err(|source| Error::FileIo {
        path: output_file.clone(),
        source,
    })
}

#[cfg(test)]
pub fn testdata_dir() -> std::path::PathBuf {
    // cargo test seems to run in the project directory
    // VSCode test seems to run in the workspace directory
    // probe for the file we want in hopes of finding it regardless

    ["./resources/testdata", "../resources/testdata"]
        .iter()
        .map(std::path::PathBuf::from)
        .find(|pb| pb.exists())
        .unwrap()
}

#[cfg(test)]
mod tests {

    use std::{
        collections::{BTreeMap, HashMap, HashSet},
        fs,
        path::Path,
        sync::Arc,
    };

    use chrono::{Duration, TimeZone, Utc};
    use fontbe::orchestration::{AnyWorkId, Context as BeContext, WorkId as BeWorkIdentifier};
    use fontdrasil::{
        coords::{NormalizedCoord, NormalizedLocation},
        orchestration::Access,
        types::{GlyphName, WidthClass},
        variations::{Tent, VariationRegion},
    };
    use fontir::{
        ir::{self, GlobalMetric, GlyphOrder, KernGroup, KernPair, KernSide},
        orchestration::{Context as FeContext, WorkId as FeWorkIdentifier},
    };
    use kurbo::{Point, Rect};
    use log::info;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use skrifa::{MetadataProvider, charmap::Charmap, instance::Size, outline::DrawSettings};
    use tempfile::{TempDir, tempdir};
    use write_fonts::{
        dump_table,
        read::{
            FontData, FontRead, FontRef, TableProvider,
            tables::{
                cmap::{Cmap, CmapSubtable},
                colr::{Colr, Paint, PaintGlyph},
                cpal::ColorRecord,
                gasp::GaspRangeBehavior,
                glyf::{self, CompositeGlyph, CurvePoint, Glyf},
                gpos::{
                    AnchorTable, Gpos, MarkBasePos, MarkBasePosFormat1, PositionLookup, SinglePos,
                },
                gsub::{SingleSubst, SubstitutionLookup},
                hmtx::Hmtx,
                layout::FeatureParams,
                loca::Loca,
                name::Name,
                os2::SelectionFlags,
                post::Post,
                variations::{DeltaSetIndexMap, ItemVariationData, ItemVariationStore},
            },
        },
        tables::{
            gdef::GlyphClassDef,
            glyf::{Bbox, Glyph as RawGlyph},
            head,
            loca::LocaFormat,
            meta::{DataMapRecord, Metadata, ScriptLangTag},
        },
        types::{F2Dot14, GlyphId, GlyphId16, MajorMinor, NameId, Tag, Version16Dot16},
    };

    use super::*;
    use crate::work::AnyAccess;

    struct TestCompile {
        /// we need to hold onto this because when it goes out of scope,
        /// the directory is deleted.
        temp: TempDir,
        work_executed: HashSet<AnyWorkId>,
        fe_context: FeContext,
        be_context: BeContext,
        raw_font: Vec<u8>,
        options: Options,
        workload: Workload,
    }

    impl Options {
        /// Create test options with default settings
        fn for_test(build_dir: &Path) -> Options {
            Options {
                output_file: Some(build_dir.join("font.ttf")),
                ..Default::default()
            }
        }
    }

    impl TestCompile {
        fn new(source_file: &str, adjust_options: impl Fn(Options) -> Options) -> TestCompile {
            Self::new_with_source_options(source_file, &SourceOptions::default(), adjust_options)
        }

        fn new_with_source_options(
            source_file: &str,
            source_options: &SourceOptions,
            adjust_options: impl Fn(Options) -> Options,
        ) -> TestCompile {
            let input = Input::new(&testdata_dir().join(source_file)).unwrap();
            let source = input.create_source(source_options).unwrap();
            Self::with_source(source, adjust_options)
        }

        /// Compile `source`, already created; see [`create_source_or_pin`].
        fn with_source(
            source: Box<dyn Source>,
            adjust_options: impl FnOnce(Options) -> Options,
        ) -> TestCompile {
            let _ = tracing_subscriber::fmt().with_test_writer().try_init();

            let temp_dir = tempdir().unwrap();
            let options = adjust_options(Options::for_test(temp_dir.path()));

            info!("Compile {options:?}");

            let flags = merge_compilation_flags(&options, &*source);

            init_paths(&options).unwrap();

            let fe_context = FeContext::new_root_for_instance(flags, options.instance.clone());
            let be_context = BeContext::new_root(
                flags,
                Some(crate::version().into()),
                options.debug_dir.clone(),
                options.compile_debg,
                &fe_context.read_only(),
            );
            let workload = Workload::new(
                source,
                options.skip_features,
                flags,
                options.instance.clone(),
            )
            .unwrap();

            TestCompile {
                temp: temp_dir,
                work_executed: HashSet::new(),
                fe_context,
                be_context,
                raw_font: Vec::new(),
                options,
                workload,
            }
        }

        fn run(&mut self) {
            let completed = self
                .workload
                .run_for_test(&self.fe_context, &self.be_context)
                .expect("compile failed");

            self.work_executed = completed;

            write_font_file(&self.options, &self.be_context).unwrap();

            self.raw_font = self.be_context.font.get().to_vec();
        }

        fn compile_source(source: &str) -> TestCompile {
            TestCompile::compile(source, |options| options)
        }

        /// Compile a static source as upstream fontc does, without removing
        /// its overlaps (what `--keep-overlaps` asks for).
        fn compile_source_keeping_overlaps(source: &str) -> TestCompile {
            TestCompile::compile(source, |mut options| {
                options.flags.set(Flags::REMOVE_OVERLAPS, false);
                options
            })
        }

        /// Run a compile we expect to fail, and return the error
        ///
        /// Unlike [`TestCompile::run`] this leaves the contexts intact, so the
        /// state we got to before failing can be inspected.
        fn run_expect_err(&mut self) -> Error {
            self.workload
                .run_for_test(&self.fe_context, &self.be_context)
                .expect_err("compile should have failed")
        }

        fn compile(source: &str, adjust_options: impl Fn(Options) -> Options) -> TestCompile {
            let mut result = Self::new(source, adjust_options);
            result.run();
            result
        }

        fn get_glyph_index(&self, name: &str) -> Option<u32> {
            self.fe_context
                .glyph_order
                .get()
                .glyph_id(name)
                .map(|v| v.to_u16() as u32)
        }

        fn get_glyph_name(&self, gid: GlyphId16) -> Option<GlyphName> {
            self.fe_context
                .glyph_order
                .get()
                .glyph_name(gid.to_u32() as usize)
                .cloned()
        }

        fn contains_glyph(&self, name: &str) -> bool {
            self.get_glyph_index(name).is_some()
        }

        /// Returns the GlyphId16 (or NOTDEF, if not present)
        fn get_gid(&self, name: &str) -> GlyphId16 {
            let raw = self.get_glyph_index(name).unwrap_or_default();
            GlyphId16::new(raw as u16)
        }

        fn glyphs(&self) -> Glyphs {
            Glyphs {
                loca_format: *self.be_context.loca_format.get(),
                raw_glyf: self.be_context.glyf.get().to_vec(),
                raw_loca: self.be_context.loca.get().to_vec(),
            }
        }

        fn font(&self) -> FontRef<'_> {
            FontRef::new(&self.raw_font).unwrap()
        }

        fn read_be_glyph(&self, name: &str) -> RawGlyph {
            let id = AnyWorkId::Be(BeWorkIdentifier::GlyfFragment(name.into()));
            self.be_context.glyphs.get(&id).data.clone()
        }

        fn read_ir_glyph(&self, name: &str) -> ir::Glyph {
            (*self.fe_context.get_glyph(name)).clone()
        }
    }

    struct Glyphs {
        loca_format: LocaFormat,
        raw_glyf: Vec<u8>,
        raw_loca: Vec<u8>,
    }

    impl Glyphs {
        fn read(&self) -> Vec<Option<glyf::Glyph<'_>>> {
            let glyf = Glyf::read(FontData::new(&self.raw_glyf)).unwrap();
            let loca = Loca::read(
                FontData::new(&self.raw_loca),
                self.loca_format == LocaFormat::Long,
            )
            .unwrap();
            (0..loca.len())
                .map(|gid| loca.get_glyf(GlyphId16::new(gid as u16).into(), &glyf))
                .map(|r| r.unwrap())
                .collect()
        }
    }

    fn assert_compile_work(source: &str, glyphs: Vec<&str>) {
        let result = TestCompile::compile_source(source);
        let mut completed = result.work_executed.iter().cloned().collect::<Vec<_>>();

        let mut expected = vec![
            AnyWorkId::Fe(FeWorkIdentifier::StaticMetadata),
            FeWorkIdentifier::ColorPalettes.into(),
            FeWorkIdentifier::GlobalMetrics.into(),
            FeWorkIdentifier::PaintGraph.into(),
            FeWorkIdentifier::PreliminaryGlyphOrder.into(),
            FeWorkIdentifier::GlyphOrder.into(),
            FeWorkIdentifier::PreliminaryGdefCategories.into(),
            FeWorkIdentifier::Features.into(),
            FeWorkIdentifier::KerningLocations.into(),
            FeWorkIdentifier::KernInstance(NormalizedLocation::for_pos(&[("wght", 0.0)])).into(),
            FeWorkIdentifier::KernInstance(NormalizedLocation::for_pos(&[("wght", 1.0)])).into(),
            BeWorkIdentifier::Features.into(),
            BeWorkIdentifier::DEFAULT_FEATURES_AST.into(),
            BeWorkIdentifier::Avar.into(),
            BeWorkIdentifier::Cmap.into(),
            BeWorkIdentifier::Colr.into(),
            BeWorkIdentifier::Cpal.into(),
            BeWorkIdentifier::Svg.into(),
            BeWorkIdentifier::Font.into(),
            BeWorkIdentifier::Fvar.into(),
            BeWorkIdentifier::Gasp.into(),
            BeWorkIdentifier::Glyf.into(),
            BeWorkIdentifier::Gpos.into(),
            BeWorkIdentifier::Gsub.into(),
            BeWorkIdentifier::Gdef.into(),
            BeWorkIdentifier::Gvar.into(),
            BeWorkIdentifier::Head.into(),
            BeWorkIdentifier::Hhea.into(),
            BeWorkIdentifier::Hmtx.into(),
            BeWorkIdentifier::Hvar.into(),
            BeWorkIdentifier::GatherIrKerning.into(),
            BeWorkIdentifier::KernFragment(0).into(),
            BeWorkIdentifier::GatherBeKerning.into(),
            BeWorkIdentifier::ExtraFeaTables.into(),
            BeWorkIdentifier::Loca.into(),
            BeWorkIdentifier::LocaFormat.into(),
            BeWorkIdentifier::Marks.into(),
            BeWorkIdentifier::Maxp.into(),
            BeWorkIdentifier::Meta.into(),
            BeWorkIdentifier::Mvar.into(),
            BeWorkIdentifier::Name.into(),
            BeWorkIdentifier::Os2.into(),
            BeWorkIdentifier::Post.into(),
            BeWorkIdentifier::Stat.into(),
            BeWorkIdentifier::Varc.into(),
            BeWorkIdentifier::Vhea.into(),
            BeWorkIdentifier::Vmtx.into(),
            BeWorkIdentifier::Vorg.into(),
            BeWorkIdentifier::Vvar.into(),
        ];

        expected.extend(
            glyphs
                .iter()
                .map(|n| FeWorkIdentifier::Glyph((*n).into()).into()),
        );
        expected.extend(
            glyphs
                .iter()
                .map(|n| FeWorkIdentifier::Anchor((*n).into()).into()),
        );
        expected.extend(
            glyphs
                .iter()
                .map(|n| BeWorkIdentifier::GlyfFragment((*n).into()).into()),
        );
        expected.extend(
            glyphs
                .iter()
                .map(|n| BeWorkIdentifier::GvarFragment((*n).into()).into()),
        );

        expected.extend(vec![
            BeWorkIdentifier::GlyfFragment((".notdef").into()).into(),
            BeWorkIdentifier::GvarFragment((".notdef").into()).into(),
        ]);

        completed.sort();
        expected.sort();
        assert_eq!(expected, completed);
    }

    #[test]
    fn compile_work_for_designspace() {
        assert_compile_work("wght_var.designspace", vec!["bar", "plus"])
    }

    #[test]
    fn compile_work_for_glyphs() {
        assert_compile_work(
            "glyphs3/WghtVar.glyphs",
            vec![
                "bracketleft",
                "bracketright",
                "exclam",
                "hyphen",
                "manual-component",
                "space",
            ],
        )
    }

    fn assert_compiles_with_gpos_and_gsub(
        source: &str,
        adjust_options: impl Fn(Options) -> Options,
    ) -> TestCompile {
        let result = TestCompile::compile(source, adjust_options);

        let font = result.font();

        let gpos = font.gpos();
        let gsub = font.gsub();
        assert!(
            gpos.is_ok() && gsub.is_ok(),
            "\ngpos: {:?}\ngsub: {:?}",
            gpos.err(),
            gsub.err()
        );

        result
    }
    #[test]
    fn compile_fea() {
        assert_compiles_with_gpos_and_gsub("static.designspace", |o| o);
    }

    #[test]
    fn compile_fea_with_includes() {
        assert_compiles_with_gpos_and_gsub("fea_include.designspace", |o| o);
    }

    #[test]
    fn compile_fea_with_includes_resolved() {
        assert_compiles_with_gpos_and_gsub("fea_include_resolve.designspace", |o| o);
    }

    // The strongest check we have on the merge: two masters with their own
    // features.fea must produce exactly what one features.fea written in
    // variable syntax produces.
    #[test]
    fn masters_whose_gsub_disagrees_are_rejected() {
        // fontmake compiles each master's features and has varLib merge them,
        // which fails when the masters' GSUB differs. fea_differ's default
        // master (Regular, deliberately the second source) has 'liga'; the
        // other master has 'dlig'.
        let mut result = TestCompile::new("fea_differ.designspace", |options| options);
        let error = result.run_expect_err();
        let Error::Backend(fontbe::error::Error::FeaMergeError(_)) = &error else {
            panic!("expected a merge error, got {error:?}");
        };
    }

    #[test]
    fn merged_fea_matches_variable_syntax_fea() {
        let merged = TestCompile::compile_source("variable_fea/VarFea.designspace");
        let one_shot = TestCompile::compile_source("variable_fea/VarFeaOneShot.designspace");

        for tag in [Tag::new(b"GPOS"), Tag::new(b"GDEF")] {
            let merged = merged.font().table_data(tag).map(|d| d.as_bytes().to_vec());
            let one_shot = one_shot
                .font()
                .table_data(tag)
                .map(|d| d.as_bytes().to_vec());
            assert!(merged.is_some(), "{tag} should be present");
            assert_eq!(merged, one_shot, "{tag} differs from the one-shot compile");
        }
    }

    // A point axis is not in the variation model, so it must not stop us from
    // recognizing the default master's FEA.
    //
    // fontmake still writes the point axis to fvar (see
    // `point_axis_the_source_asked_for_reaches_the_font`), so the variation store's regions span it
    // too and GDEF differs by that one region axis; GPOS is unchanged.
    #[test]
    fn merged_fea_with_point_axis() {
        let point_axis = TestCompile::compile_source("variable_fea/VarFeaPointAxis.designspace");
        let no_point_axis = TestCompile::compile_source("variable_fea/VarFea.designspace");

        let region_axis_count = |result: &TestCompile| {
            result
                .font()
                .gdef()
                .unwrap()
                .item_var_store()
                .expect("merged GPOS needs an ItemVariationStore")
                .unwrap()
                .variation_region_list()
                .unwrap()
                .axis_count()
        };
        assert_eq!(region_axis_count(&no_point_axis), 1);
        assert_eq!(region_axis_count(&point_axis), 2);

        let gpos = |result: &TestCompile| {
            result
                .font()
                .table_data(Tag::new(b"GPOS"))
                .map(|d| d.as_bytes().to_vec())
        };
        assert!(gpos(&point_axis).is_some(), "GPOS should be present");
        assert_eq!(
            gpos(&point_axis),
            gpos(&no_point_axis),
            "GPOS differs from the compile without a point axis"
        );
    }

    #[test]
    fn masters_with_unmergeable_fea_are_rejected() {
        // GSUB cannot vary: only the GsubBold master has a liga feature, so
        // there is nothing sensible to merge and the BE must say so.
        let mut result =
            TestCompile::new("variable_fea/VarFeaGsubMismatch.designspace", |options| {
                options
            });
        let error = result.run_expect_err();
        let Error::Backend(fontbe::error::Error::FeaMergeError(merge_error)) = &error else {
            panic!("expected a merge error, got {error:?}");
        };
        assert_eq!(
            merge_error.to_string(),
            "master 1: GSUB lookups differ from the default master"
        );
    }

    #[test]
    fn masters_with_differing_fea_are_merged() {
        // Regular has `pos A <10 0 20 0>`, Bold `pos A <30 0 40 0>`; each is
        // compiled by its own job and the two are merged into one variable
        // single positioning lookup.
        let result = TestCompile::compile_source("variable_fea/VarFea.designspace");

        // both masters' fea got compiled, in their own jobs
        let mut compiled = result
            .be_context
            .fea_asts
            .all()
            .iter()
            .map(|(id, ast)| {
                assert_eq!(*id, BeWorkIdentifier::FeaturesAst(ast.idx).into());
                ast.idx
            })
            .collect::<Vec<_>>();
        compiled.sort();
        assert_eq!(compiled, vec![0, 1]);

        let font = result.font();
        let gpos = font.gpos().unwrap();
        let lookup = gpos.lookup_list().unwrap().lookups().get(0).unwrap();
        let PositionLookup::Single(lookup) = lookup else {
            panic!("expected a single positioning lookup");
        };
        let SinglePos::Format1(single) = lookup.subtables().get(0).unwrap() else {
            panic!("expected SinglePosFormat1");
        };
        let value = single.value_record();

        // the default master's values, with a device table pointing at deltas
        assert_eq!(value.x_placement(), Some(10));
        assert_eq!(value.x_advance(), Some(20));
        assert!(
            value.x_placement_device().is_some() && value.x_advance_device().is_some(),
            "both varying fields should carry a VariationIndex"
        );

        // Bold is +20 on both fields, so one shared delta set of 20
        let ivs = font
            .gdef()
            .unwrap()
            .item_var_store()
            .expect("merged GPOS needs an ItemVariationStore")
            .unwrap();
        let deltas = ivs
            .item_variation_data()
            .iter()
            .flat_map(|data| delta_sets(&data.unwrap().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(deltas, vec![vec![20]]);
    }

    #[test]
    fn compile_debg_emits_debg_table() {
        let result = TestCompile::compile("static.designspace", |mut args| {
            args.compile_debg = true;
            args
        });
        let font = result.font();
        let tags: Vec<_> = font
            .table_directory
            .table_records()
            .iter()
            .map(|tr| tr.tag())
            .collect();
        assert!(
            tags.contains(&Tag::new(b"Debg")),
            "expected Debg table in font, found: {tags:?}"
        );
    }

    #[test]
    fn compile_fontra_variable_composites_to_varc() {
        // VARC is opt-in through --emit-varc-table.
        let result = TestCompile::compile("fontra/component.fontra", |mut options| {
            options.flags.set(Flags::EMIT_VARC_TABLE, true);
            options
        });
        let font = result.font();
        let tags: Vec<_> = font
            .table_directory
            .table_records()
            .iter()
            .map(|tr| tr.tag())
            .collect();
        assert!(
            tags.contains(&Tag::new(b"VARC")),
            "expected VARC table, found: {tags:?}"
        );
        // The glyphs have 4, 6 and 3 local axes, the glyphs share the tags,
        // so fvar has the wght axis and six hidden axes.
        assert_eq!(7, font.fvar().unwrap().axis_count());
        // uni4E00 is a variable composite and must be covered by VARC.
        let gid = result.get_glyph_index("uni4E00").expect("uni4E00 exists") as u16;
        let varc = font.varc().expect("VARC parses");
        let nth = varc
            .coverage()
            .unwrap()
            .get(GlyphId16::new(gid))
            .expect("uni4E00 should be covered by VARC");

        // The component transform and axis values vary along wght, so the
        // table needs a variation store.
        assert!(
            varc.multi_var_store().is_some(),
            "VARC should carry a variation store"
        );
        let component = varc
            .glyph(nth as usize)
            .unwrap()
            .components()
            .next()
            .unwrap()
            .unwrap();
        assert!(
            component.transform_var_index().is_some(),
            "component transform should vary"
        );
        assert!(
            component.axis_values_var_index().is_some(),
            "component axis values should vary"
        );
    }

    #[test]
    fn compile_fontra_variable_composites_decompose_by_default() {
        // Without --emit-varc-table a variable composite decomposes into
        // contours, as Fontra's export does.
        let result = TestCompile::compile_source("fontra/component.fontra");
        let font = result.font();
        let tags: Vec<_> = font
            .table_directory
            .table_records()
            .iter()
            .map(|tr| tr.tag())
            .collect();
        assert!(
            !tags.contains(&Tag::new(b"VARC")),
            "VARC should not be present by default, found: {tags:?}"
        );
        // The glyph-local axes are not fvar axes.
        assert_eq!(1, font.fvar().unwrap().axis_count());
        // uni4E00 is a variable composite. Decomposed it becomes a simple
        // glyph with contours.
        let gid = result.get_glyph_index("uni4E00").expect("uni4E00 exists") as usize;
        let glyphs = result.glyphs();
        let glyphs = glyphs.read();
        match glyphs.get(gid).and_then(|g| g.as_ref()) {
            Some(glyf::Glyph::Simple(glyph)) => assert!(
                glyph.number_of_contours() > 0,
                "decomposed uni4E00 should have contours"
            ),
            _ => panic!("uni4E00 should decompose to a simple glyph"),
        }
    }

    #[test]
    fn compile_fontra_anchors() {
        let result = TestCompile::compile_source("fontra/Raqq.fontra");
        let anchors = result
            .fe_context
            .anchors
            .get(&FeWorkIdentifier::Anchor("kashida-ar".into()));
        let entry = anchors
            .anchors
            .iter()
            .find(|a| a.original_name == "entry")
            .expect("entry anchor");
        assert!(entry.is_cursive());
        assert_eq!((100.0, 0.0), (entry.default_pos().x, entry.default_pos().y));
        // The curs and mark features come from the anchors.
        let font = result.font();
        let gpos = font.gpos().expect("GPOS");
        let features: Vec<_> = gpos
            .feature_list()
            .unwrap()
            .feature_records()
            .iter()
            .map(|f| f.feature_tag())
            .collect();
        assert!(features.contains(&Tag::new(b"curs")), "{features:?}");
        assert!(features.contains(&Tag::new(b"mark")), "{features:?}");
    }

    #[test]
    fn compile_fontra_kerning() {
        let result = TestCompile::compile_source("fontra/Raqq.fontra");
        let adjustments = &result.be_context.all_kerning_pairs.get().adjustments;
        let value_of = |pair: &KernPair| {
            adjustments
                .iter()
                .find(|(candidate, _)| candidate == pair)
                .map(|(_, values)| values.values().map(|v| v.0).collect::<Vec<_>>())
        };
        // From kerning.csv: "@feh.medi;@ain.beh;2" and "@feh.medi;@feh.init.beh;-3"
        // at the single Regular source. The pairs are Arabic, so they flip
        // from the visual order of Fontra to the writing order.
        assert_eq!(
            Some(vec![2.0]),
            value_of(&(
                KernSide::Group(KernGroup::Side1("ain.beh".into())),
                KernSide::Group(KernGroup::Side2("feh.medi".into())),
            ))
        );
        assert_eq!(
            Some(vec![-3.0]),
            value_of(&(
                KernSide::Group(KernGroup::Side1("feh.init.beh".into())),
                KernSide::Group(KernGroup::Side2("feh.medi".into())),
            ))
        );
    }

    #[test]
    fn compile_fontra_stat_axis_values() {
        let result = TestCompile::compile_source("fontra/vertical.fontra");
        let font = result.font();
        let stat = font.stat().unwrap();
        let name = font.name().unwrap();
        let string_of = |id: NameId| {
            name.name_record()
                .iter()
                .find(|record| record.name_id() == id)
                .map(|record| {
                    record
                        .string(name.string_data())
                        .unwrap()
                        .chars()
                        .collect::<String>()
                })
        };

        let axis_values = stat.offset_to_axis_values().unwrap().unwrap();
        let values = axis_values.axis_values();
        assert_eq!(2, values.len());
        let regular = values.get(0).unwrap();
        let write_fonts::read::tables::stat::AxisValue::Format3(regular) = regular else {
            panic!("Regular should be format 3");
        };
        assert_eq!(0, regular.axis_index());
        assert_eq!(400.0, regular.value().to_f64());
        assert_eq!(700.0, regular.linked_value().to_f64());
        assert!(regular.flags().contains(
            write_fonts::read::tables::stat::AxisValueTableFlags::ELIDABLE_AXIS_VALUE_NAME
        ));
        assert_eq!(
            Some("Regular".to_string()),
            string_of(regular.value_name_id())
        );
        let bold = values.get(1).unwrap();
        let write_fonts::read::tables::stat::AxisValue::Format1(bold) = bold else {
            panic!("Bold should be format 1");
        };
        assert_eq!(700.0, bold.value().to_f64());
        assert_eq!(Some("Bold".to_string()), string_of(bold.value_name_id()));

        // The elided fallback reuses the Regular label's name entry.
        assert_eq!(
            Some("Regular".to_string()),
            string_of(stat.elided_fallback_name_id().unwrap())
        );
    }

    #[test]
    fn compile_fontra_font_info() {
        // The UFO fontInfo attributes Fontra round-trips through customData.
        let result = TestCompile::compile_source("fontra/vertical.fontra");
        let font = result.font();
        let os2 = font.os2().unwrap();
        // A variable font's usWeightClass comes from the wght axis default,
        // the authored width class passes through.
        assert_eq!(400, os2.us_weight_class());
        assert_eq!(3, os2.us_width_class());
        assert_eq!(0, os2.fs_type());
        assert_eq!(
            SelectionFlags::REGULAR | SelectionFlags::USE_TYPO_METRICS,
            os2.fs_selection()
        );
        assert_eq!(725, os2.s_typo_ascender());
        assert_eq!(-275, os2.s_typo_descender());
        let hhea = font.hhea().unwrap();
        assert_eq!(950, hhea.caret_slope_rise());
        let post = font.post().unwrap();
        assert_eq!(-120, post.underline_position().to_i16());
        assert_eq!(60, post.underline_thickness().to_i16());
    }

    #[test]
    fn compile_fontra_style_names() {
        let result = TestCompile::compile_source("fontra/MutatorSans.fontra");
        let font = result.font();
        let revision = font.head().unwrap().font_revision().to_f64();
        assert_eq!(1.002, (revision * 1000.0).round() / 1000.0);
        let name = font.name().unwrap();
        assert_eq!(
            vec![
                Some("MutatorMathTest LightCondensed".to_string()),
                Some("Regular".to_string()),
                Some("MutatorMathTest".to_string()),
                Some("LightCondensed".to_string()),
            ],
            [
                NameId::FAMILY_NAME,
                NameId::SUBFAMILY_NAME,
                NameId::TYPOGRAPHIC_FAMILY_NAME,
                NameId::TYPOGRAPHIC_SUBFAMILY_NAME,
            ]
            .map(|id| resolve_name(&name, id))
        );
    }

    #[test]
    fn compile_fontra_discrete_axis_pinned() {
        // MutatorSans has a discrete italic axis. It is pinned to its default,
        // and the font has the two continuous axes.
        let result = TestCompile::compile_source("fontra/MutatorSans.fontra");
        let font = result.font();
        let fvar = font.fvar().unwrap();
        let tags: Vec<_> = fvar.axes().unwrap().iter().map(|a| a.axis_tag()).collect();
        assert_eq!(vec![Tag::new(b"wght"), Tag::new(b"wdth")], tags);
    }

    #[test]
    fn compile_fontra_glyph_axes_are_fvar_axes_with_varc() {
        // With the VARC table the glyph-local axis depth of vbase is a hidden
        // fvar axis, without the table it is not in fvar.
        let result = TestCompile::compile("fontra/vertical.fontra", |mut options| {
            options.flags.set(Flags::EMIT_VARC_TABLE, true);
            options
        });
        let font = result.font();
        let fvar = font.fvar().unwrap();
        let tags: Vec<_> = fvar.axes().unwrap().iter().map(|a| a.axis_tag()).collect();
        assert_eq!(vec![Tag::new(b"wght"), Tag::new(b"V000")], tags);

        let result = TestCompile::compile_source("fontra/vertical.fontra");
        assert_eq!(1, result.font().fvar().unwrap().axis_count());
    }

    #[test]
    fn compile_fontra_unset_glyph_axis_stays_at_default() {
        // g uses part at height=100, and part uses box with no location.
        // box must stay at width=0, so g is 100 units wide.
        let expected = Rect::new(0.0, 0.0, 100.0, 450.0);
        let result = TestCompile::compile_source("fontra/nested-glyph-axes.fontra");
        assert_eq!(expected, cbox_of_char(0x67, &result.font(), vec![0.0]));
        let result = TestCompile::compile("fontra/nested-glyph-axes.fontra", |mut options| {
            options.flags.set(Flags::EMIT_VARC_TABLE, true);
            options
        });
        assert_eq!(expected, cbox_of_char(0x67, &result.font(), vec![0.0, 0.0]));
    }

    #[test]
    fn compile_fontra_drops_the_anchors_off_the_local_default() {
        // _part.shoulder has the glyph-local axes crotchDepth and
        // shoulderWidth, and its connect anchor moves along shoulderWidth.
        // Without a VARC table only the positions at the local default
        // remain, one per font master, and their locations have only wght.
        let result = TestCompile::compile_source("fontra/GlyphsUnitTestSans3.fontra");
        let anchors = result
            .fe_context
            .anchors
            .get(&FeWorkIdentifier::Anchor("_part.shoulder".into()));
        let connect = anchors
            .anchors
            .iter()
            .find(|a| a.original_name == "connect")
            .expect("connect anchor");
        assert_eq!(455.0, connect.default_pos().x);
        let mut xs: Vec<_> = connect
            .positions
            .iter()
            .map(|(location, point)| {
                assert_eq!(
                    vec![Tag::new(b"wght")],
                    location.axis_tags().copied().collect::<Vec<_>>()
                );
                point.x
            })
            .collect();
        xs.sort_by(f64::total_cmp);
        assert_eq!(vec![411.0, 455.0, 530.0], xs);
    }

    fn avar_deltas(font: &FontRef, coords: &[f32]) -> Vec<i32> {
        let avar = font.avar().unwrap();
        assert_eq!(MajorMinor::VERSION_2_0, avar.version());
        let axis_index_map = avar.axis_index_map().unwrap().unwrap();
        let var_store = avar.var_store().unwrap().unwrap();
        assert_eq!(font.fvar().unwrap().axis_count() as usize, coords.len());
        let coords: Vec<_> = coords.iter().copied().map(F2Dot14::from_f32).collect();
        (0..coords.len() as u32)
            .map(|axis_idx| {
                let index = axis_index_map.get(axis_idx).unwrap();
                var_store.compute_delta(index, &coords).unwrap().to_i32()
            })
            .collect()
    }

    #[test]
    fn compile_fontra_cross_axis_mappings() {
        // The active mapping moves bold to width 200.
        let result = TestCompile::compile_source("fontra/MutatorSans.fontra");
        let font = result.font();
        assert_eq!(vec![0, 3277], avar_deltas(&font, &[1.0, 0.0]));
        assert_eq!(vec![0, 0], avar_deltas(&font, &[0.0, 0.0]));
        // An input at the default width applies at every width.
        assert_eq!(vec![0, 3277], avar_deltas(&font, &[1.0, 1.0]));
    }

    #[test]
    fn compile_fontra_feature_variations() {
        // The two rules of MutatorSans have overlapping regions, so the overlay
        // gives three records.
        let result = TestCompile::compile_source("fontra/MutatorSans.fontra");
        let gsub = result.font().gsub().unwrap();
        let feature_list = gsub.feature_list().unwrap();
        let rclt_idx = feature_list
            .feature_records()
            .iter()
            .position(|rec| rec.feature_tag() == "rclt")
            .unwrap();
        let featvars = gsub.feature_variations().unwrap().unwrap();
        assert_eq!(3, featvars.feature_variation_records().len());
        let rclt_replacement = get_first_feature_substitution(gsub, rclt_idx);
        assert!(!rclt_replacement.lookup_list_indices().is_empty());
    }

    #[test]
    fn compile_fontra_clamps_out_of_range_sources() {
        // behDotless-ar has a source below the Mashq axis minimum. Without the
        // clamp its location normalizes outside [-1, 1], and the GDEF variation
        // store gets a region with its peak outside its start and end.
        let result = TestCompile::compile_source("fontra/Raqq.fontra");
        let font = result.font();
        let gdef = font.gdef().expect("GDEF");
        let var_store = gdef.item_var_store().expect("variation store").unwrap();
        for region in var_store
            .variation_region_list()
            .unwrap()
            .variation_regions()
            .iter()
        {
            for axis in region.unwrap().region_axes() {
                let (start, peak, end) = (
                    axis.start_coord().to_f32(),
                    axis.peak_coord().to_f32(),
                    axis.end_coord().to_f32(),
                );
                assert!(
                    start <= peak && peak <= end,
                    "invalid region ({start}, {peak}, {end})"
                );
            }
        }
    }

    #[test]
    fn compile_fontra_kerning_without_default_source() {
        // vertical.fontra kerns only at bold. The default location anchors the
        // variation model with an instance that has groups and no pairs, so
        // the pair is zero there and the authored value is at bold.
        let result = TestCompile::compile_source("fontra/vertical.fontra");
        let adjustments = &result.be_context.all_kerning_pairs.get().adjustments;
        let pair = (
            KernSide::Group(KernGroup::Side1("pair1".into())),
            KernSide::Glyph(GlyphName::new("vcomp")),
        );
        let values: Vec<(f64, f64)> = adjustments
            .iter()
            .find(|(candidate, _)| *candidate == pair)
            .map(|(_, values)| {
                values
                    .iter()
                    .map(|(loc, v)| (loc.get(Tag::new(b"wght")).unwrap().to_f64(), v.0))
                    .collect()
            })
            .expect("group pair present");
        assert_eq!(vec![(0.0, 0.0), (1.0, -30.0)], values);

        let static_metadata = result.fe_context.static_metadata.get();
        let default_instance = result
            .fe_context
            .kerning_at
            .get(&FeWorkIdentifier::KernInstance(
                static_metadata.default_location().clone(),
            ));
        assert!(default_instance.kerns.is_empty());
        assert!(
            default_instance
                .groups
                .contains_key(&KernGroup::Side1("pair1".into()))
        );
    }

    #[test]
    fn compile_fontra_vertical_metrics() {
        let result = TestCompile::compile("fontra/vertical.fontra", |mut options| {
            options.flags.set(Flags::EMIT_VARC_TABLE, true);
            options
        });
        let font = result.font();

        let vhea = font.vhea().expect("vhea");
        assert_eq!(500, vhea.ascender().to_i16());
        assert_eq!(-500, vhea.descender().to_i16());
        assert_eq!(0, vhea.line_gap().to_i16());

        // vcomp advance height and top side bearing come from its authored
        // yAdvance and verticalOrigin, not the typo-metrics fallbacks.
        let vmtx = font.vmtx().expect("vmtx");
        let gid = GlyphId::new(result.get_glyph_index("vcomp").expect("vcomp exists"));
        assert_eq!(
            (Some(950), Some(880)),
            (vmtx.advance(gid), vmtx.side_bearing(gid))
        );

        // vcomp has no contours and a constant horizontal advance, so gvar
        // data can only come from the vertical phantom points.
        let varc = font.varc().expect("VARC");
        assert!(
            varc.coverage().unwrap().get(gid).is_some(),
            "vcomp should be covered by VARC"
        );
        assert!(
            gvar_tuple_count(&result, "vcomp") > 0,
            "vcomp should have gvar phantom deltas"
        );

        // The sparse medium source is not a metrics master, so the constant
        // metrics produce no MVAR.
        assert!(font.mvar().is_err(), "MVAR should not be present");
    }

    #[test]
    fn no_debg_table_by_default() {
        let result = TestCompile::compile_source("static.designspace");
        let font = result.font();
        let tags: Vec<_> = font
            .table_directory
            .table_records()
            .iter()
            .map(|tr| tr.tag())
            .collect();
        assert!(
            !tags.contains(&Tag::new(b"Debg")),
            "Debg table should not be present by default, found: {tags:?}"
        );
    }

    fn build_contour_and_composite_glyph(prefer_simple_glyphs: bool) -> (TestCompile, ir::Glyph) {
        let result = TestCompile::compile("glyphs2/MixedContourComponent.glyphs", |mut args| {
            args.flags
                .set(Flags::PREFER_SIMPLE_GLYPHS, prefer_simple_glyphs); // <-- important :)
            // the decomposed contour overlaps the glyph's own; keep both, so
            // what this checks is the decomposition alone
            args.flags.remove(Flags::REMOVE_OVERLAPS);
            args
        });

        let glyph = result
            .fe_context
            .glyphs
            .get(&FeWorkIdentifier::Glyph("contour_and_component".into()));

        assert_eq!(1, glyph.sources().len());
        (result, (*glyph).clone())
    }

    #[test]
    fn resolve_contour_and_composite_glyph_in_non_legacy_mode() {
        let (result, glyph) = build_contour_and_composite_glyph(false);
        assert!(glyph.default_instance().contours.is_empty(), "{glyph:?}");
        assert_eq!(2, glyph.default_instance().components.len(), "{glyph:?}");

        let RawGlyph::Composite(glyph) = result.read_be_glyph(glyph.name.as_str()) else {
            panic!("Expected a simple glyph");
        };
        let raw_glyph = dump_table(&glyph).unwrap();
        let glyph = CompositeGlyph::read(FontData::new(&raw_glyph)).unwrap();
        // -1: composite, per https://learn.microsoft.com/en-us/typography/opentype/spec/glyf
        assert_eq!(-1, glyph.number_of_contours());
    }

    #[test]
    fn resolve_contour_and_composite_glyph_in_legacy_mode() {
        let (result, glyph) = build_contour_and_composite_glyph(true);
        assert!(glyph.default_instance().components.is_empty(), "{glyph:?}");
        assert_eq!(2, glyph.default_instance().contours.len(), "{glyph:?}");

        let RawGlyph::Simple(glyph) = result.read_be_glyph(glyph.name.as_str()) else {
            panic!("Expected a simple glyph");
        };
        assert_eq!(2, glyph.contours.len());
    }

    #[test]
    fn inconsistent_components_are_an_error() {
        // 'b' is a component of 'a' in Regular but a contour in Bold
        let mut result =
            TestCompile::new("glyphs3/InconsistentComponents.glyphs", |options| options);
        let error = result.run_expect_err();
        let Error::FontIrError(fontir::error::Error::BadGlyph(error)) = &error else {
            panic!("expected a BadGlyph error, got {error:?}");
        };
        assert_eq!(
            error.to_string(),
            "Invalid source glyph 'b': 'components differ between sources: \
             [] at Normalized {wght: 1.00}; [a] at Normalized {wght: 0.00}'"
        );
    }

    #[test]
    fn compile_simple_binary_glyph() {
        let result = TestCompile::compile_source("static.designspace");

        let RawGlyph::Simple(glyph) = result.read_be_glyph("bar") else {
            panic!("Expected a simple glyph");
        };

        assert_eq!(1, glyph.contours.len());
        assert_eq!(
            4_usize,
            glyph
                .contours
                .iter()
                .map(|c| c.iter().count())
                .sum::<usize>()
        );
        assert_eq!(
            Bbox {
                x_min: 222,
                y_min: -241,
                x_max: 295,
                y_max: 760,
            },
            glyph.bbox,
        );
    }

    #[test]
    fn compile_simple_glyphs_to_glyf_loca() {
        let result = TestCompile::compile_source("static.designspace");

        // See resources/testdata/Static-Regular.ufo/glyphs
        // generated .notdef, 8 points, 2 contours
        // space, 0 points, 0 contour
        // bar, 4 points, 1 contour
        // plus, 12 points, 1 contour
        // element of, 0 points, 0 contours
        assert_eq!(
            vec![(8, 2), (0, 0), (4, 1), (12, 1), (0, 0)],
            result
                .glyphs()
                .read()
                .iter()
                .map(|g| match g {
                    None => (0, 0),
                    Some(glyf::Glyph::Simple(glyph)) =>
                        (glyph.num_points(), glyph.number_of_contours()),
                    Some(glyf::Glyph::Composite(glyph)) => (0, glyph.number_of_contours()),
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn respect_lib_when_compiling_direct_from_ufo() {
        let result = TestCompile::compile_source("Static-Regular.ufo");
        assert!(!result.contains_glyph("skip_me"))
    }

    /// Each glyphs4 fixture is its glyphs3 twin saved as format 4 by Glyphs
    /// 4.1.1, and must compile to the same font.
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
    fn glyphs4_compiles_like_glyphs3(#[case] v3_name: &str, #[case] v4_name: &str) {
        let v3 = TestCompile::compile_source(&format!("glyphs3/{v3_name}"));
        let v4 = TestCompile::compile_source(&format!("glyphs4/{v4_name}"));
        let v3_font = v3.font();
        let v4_font = v4.font();
        let tags = |font: &FontRef| {
            font.table_directory
                .table_records()
                .iter()
                .map(|r| r.tag())
                .collect::<Vec<_>>()
        };
        assert_eq!(tags(&v3_font), tags(&v4_font));
        for tag in tags(&v3_font) {
            let mut v3_data = v3_font.table_data(tag).unwrap().as_bytes().to_vec();
            let mut v4_data = v4_font.table_data(tag).unwrap().as_bytes().to_vec();
            if tag == Tag::new(b"head") {
                // checksumAdjustment and modified are allowed to differ, and
                // so is created: it comes from the date Glyphs 4 records when
                // it saves, and the glyphs3 twins have none
                for data in [&mut v3_data, &mut v4_data] {
                    data[8..12].fill(0);
                    data[20..36].fill(0);
                }
            }
            if tag == Tag::new(b"CPAL") && v4_name == "COLRv0-2layers.glyphs" {
                // Glyphs 4 saves this fixture's made-up near-black palette
                // colors as grey with the same alpha, so compare only alpha.
                // Its own export of the two files differs the same way.
                for data in [&mut v3_data, &mut v4_data] {
                    let num_records = u16::from_be_bytes([data[6], data[7]]) as usize;
                    let offset = u32::from_be_bytes(data[8..12].try_into().unwrap()) as usize;
                    for record in data[offset..offset + 4 * num_records].chunks_mut(4) {
                        // blue, green, red, alpha
                        record[..3].fill(0);
                    }
                }
            }
            assert!(v3_data == v4_data, "'{tag}' differs for {v4_name}");
        }
    }

    #[test]
    fn missing_component_does_not_decompose_siblings() {
        // 'A' references 'B' (present) and 'F' (missing). A missing component
        // must not cause the whole glyph to be decomposed into a simple glyph;
        // 'A' should stay a composite referencing only 'B', matching fontmake.
        // https://github.com/googlefonts/fontc/issues/1858
        let result = TestCompile::compile_source("glyphs3/MissingComponent.glyphs");
        let b_gid = result.get_gid("B");

        let RawGlyph::Composite(glyph) = result.read_be_glyph("A") else {
            panic!("'A' should remain a composite glyph, not be decomposed");
        };
        let comp_gids: Vec<_> = glyph.components().iter().map(|c| c.glyph).collect();
        assert_eq!(comp_gids, vec![b_gid], "'A' should reference only 'B'");
    }

    // A component cycle used to hang the build or overflow the stack, depending
    // on whether the glyphs in the cycle also have contours.
    // https://github.com/googlefonts/fontc/issues/1062
    fn assert_component_cycle_error(source: &str, expected: &str) {
        let mut result = TestCompile::new(source, |options| options);
        let error = result.run_expect_err();
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn component_cycle_with_contours_is_an_error() {
        assert_component_cycle_error(
            "ComponentCycleMixed.designspace",
            "Component cycle through glyphs [cyca, cycb]",
        );
    }

    #[test]
    fn component_cycle_is_an_error() {
        assert_component_cycle_error(
            "ComponentCycle.ufo",
            "Component cycle through glyphs [cyca, cycb]",
        );
    }

    #[test]
    fn component_self_reference_is_an_error() {
        assert_component_cycle_error(
            "ComponentSelfReference.ufo",
            "Component cycle through glyphs [selfref]",
        );
    }

    #[test]
    fn glyphs_component_cycle_is_an_error() {
        assert_component_cycle_error(
            "glyphs3/ComponentCycle.glyphs",
            "Component cycle through glyphs [cyca, cycb, selfref]",
        );
    }

    #[test]
    fn glyphs_smart_component_cycle_is_an_error() {
        // cyca and cycb are smart components that use each other; this used to
        // panic while ordering the smart components for instantiation
        assert_component_cycle_error(
            "glyphs3/SmartComponentCycle.glyphs",
            "Component cycle through glyphs [cyca, cycb, selfref]",
        );
    }

    fn assert_name_record_error(source: &str, expected: &str) {
        let mut result = TestCompile::new(source, |options| options);
        let error = result.run_expect_err();
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn name_record_with_unsupported_encoding_is_an_error() {
        // Mac platform, Korean encoding: write-fonts can only write UTF-16
        // and Mac Roman
        assert_name_record_error(
            "glyphs3/NameTableEntryUnknownEncoding.glyphs",
            "name ID 1 (platform 1, encoding 3, language 23) uses an unsupported platform/encoding: \"가석체\"",
        );
    }

    #[test]
    fn name_record_not_encodable_in_mac_roman_is_an_error() {
        assert_name_record_error(
            "glyphs3/NameTableEntryNotMacRoman.glyphs",
            "name ID 1 (platform 1, encoding 0, language 0) has a character not in Mac Roman, '가' (U+AC00): \"가석체\"",
        );
    }

    #[test]
    fn compile_sets_xmin_eq_lsb_flag() {
        let result = TestCompile::compile_source("fontinfo.designspace");
        let head = result.font().head().unwrap();
        assert!(head.flags().contains(head::Flags::LSB_AT_X_0));
    }

    #[test]
    fn compile_obeys_family_class() {
        let result = TestCompile::compile_source("fontinfo.designspace");
        let os2 = result.font().os2().unwrap();
        assert_eq!((1 << 8) | 2, os2.s_family_class());
    }

    #[test]
    fn compile_obeys_designspace_gasp_records() {
        let result = TestCompile::compile_source("fontinfo.designspace");
        let gasp = result.font().gasp().unwrap();
        assert_eq!(
            vec![
                (
                    7,
                    GaspRangeBehavior::GASP_DOGRAY | GaspRangeBehavior::GASP_SYMMETRIC_SMOOTHING
                ),
                (
                    65535,
                    GaspRangeBehavior::GASP_GRIDFIT
                        | GaspRangeBehavior::GASP_DOGRAY
                        | GaspRangeBehavior::GASP_SYMMETRIC_GRIDFIT
                        | GaspRangeBehavior::GASP_SYMMETRIC_SMOOTHING
                ),
            ],
            gasp.gasp_ranges()
                .iter()
                .map(|r| (r.range_max_ppem(), r.range_gasp_behavior()))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn compile_obeys_glyphs_gasp_records() {
        let result = TestCompile::compile_source("glyphs3/WghtVarGasp.glyphs");
        let gasp = result.font().gasp().unwrap();
        assert_eq!(
            vec![
                (
                    8,
                    GaspRangeBehavior::GASP_DOGRAY | GaspRangeBehavior::GASP_SYMMETRIC_SMOOTHING
                ),
                (
                    20,
                    GaspRangeBehavior::GASP_GRIDFIT
                        | GaspRangeBehavior::GASP_DOGRAY
                        | GaspRangeBehavior::GASP_SYMMETRIC_GRIDFIT,
                ),
                (
                    65535,
                    GaspRangeBehavior::GASP_GRIDFIT
                        | GaspRangeBehavior::GASP_DOGRAY
                        | GaspRangeBehavior::GASP_SYMMETRIC_GRIDFIT
                        | GaspRangeBehavior::GASP_SYMMETRIC_SMOOTHING
                ),
            ],
            gasp.gasp_ranges()
                .iter()
                .map(|r| (r.range_max_ppem(), r.range_gasp_behavior()))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn compile_gasp_only_from_default() {
        let result = TestCompile::compile_source("fontinfo_var.designspace");
        assert!(result.font().gasp().is_err());
    }

    #[test]
    fn compile_prefers_variable_default_to_fontinfo_value() {
        let result = TestCompile::compile_source("fontinfo_var.designspace");
        let os2 = result.font().os2().unwrap();
        assert_eq!(
            100,
            os2.us_weight_class(),
            "We should use wght default, NOT openTypeOS2WeightClass"
        );
    }

    #[test]
    fn compile_variable_simple_glyph_with_implied_oncurves() {
        let result = TestCompile::compile_source("glyphs3/Oswald-O.glyphs");

        let glyph_data = result.glyphs();
        let glyphs = glyph_data.read();
        // the glyph 'O' contains several quad splines
        let uppercase_o = &glyphs[result.get_glyph_index("O").unwrap() as usize];
        let Some(glyf::Glyph::Simple(glyph)) = uppercase_o else {
            panic!("Expected 'O' to be a simple glyph");
        };
        assert_eq!(2, glyph.number_of_contours());
        assert_eq!(35, glyph.num_points());
        assert_eq!(
            [48, -9, 491, 817],
            [glyph.x_min(), glyph.y_min(), glyph.x_max(), glyph.y_max()]
        );
        // for brevity, we only check the first 5 points to confirm that we now get
        // multiple off-curve points in a row with impliable on-curve points omitted
        assert_eq!(
            vec![
                CurvePoint::on_curve(270, -9),
                CurvePoint::off_curve(188, -9),
                CurvePoint::off_curve(90, 55),
                CurvePoint::off_curve(48, 174),
                CurvePoint::on_curve(48, 254),
            ],
            glyph.points().take(5).collect::<Vec<_>>()
        );
    }

    #[test]
    fn compile_composite_glyphs_has_expected_glyph_types() {
        let result = TestCompile::compile_source("glyphs2/Component.glyphs");
        // Per source, glyphs should be period, comma, non_uniform_scale
        // Period is simple, the other two use it as a component
        let glyph_data = result.glyphs();
        let all_glyphs = glyph_data.read();

        assert!(matches!(
            (
                all_glyphs[result.get_glyph_index("period").unwrap() as usize]
                    .as_ref()
                    .unwrap(),
                all_glyphs[result.get_glyph_index("comma").unwrap() as usize]
                    .as_ref()
                    .unwrap(),
                all_glyphs[result.get_glyph_index("non_uniform_scale").unwrap() as usize]
                    .as_ref()
                    .unwrap(),
            ),
            (
                glyf::Glyph::Simple(..),
                glyf::Glyph::Composite(..),
                glyf::Glyph::Composite(..),
            ),
        ));
    }

    #[test]
    fn compile_composite_glyphs_to_glyf_loca() {
        let result = TestCompile::compile_source("glyphs2/Component.glyphs");
        // non-uniform scaling of period
        let period_idx = result.get_glyph_index("period").unwrap();
        let non_uniform_scale_idx = result.get_glyph_index("non_uniform_scale").unwrap();
        let glyph_data = result.glyphs();
        let glyphs = glyph_data.read();
        let Some(glyf::Glyph::Composite(glyph)) = &glyphs[non_uniform_scale_idx as usize] else {
            panic!("Expected a composite");
        };
        let component = glyph.components().next().unwrap();
        assert_eq!(period_idx, component.glyph.to_u32());

        // If we all work together we're a real transform!
        assert_component_transform(
            &component,
            [0.84519, 0.58921, -1.16109, 1.66553, -233.0, -129.0],
        );
    }

    fn assert_component_transform(component: &glyf::Component, expected_transform: [f32; 6]) {
        let [xx, yx, xy, yy, dx, dy] = expected_transform;
        assert_eq!(
            glyf::Anchor::Offset {
                x: dx as i16,
                y: dy as i16
            },
            component.anchor
        );
        assert_eq!(
            glyf::Transform {
                xx: F2Dot14::from_f32(xx),
                yx: F2Dot14::from_f32(yx),
                xy: F2Dot14::from_f32(xy),
                yy: F2Dot14::from_f32(yy),
            },
            component.transform
        );
    }

    #[test]
    fn compile_composite_glyphs_to_glyf_loca_applies_transforms() {
        let result = TestCompile::compile_source("glyphs2/Component.glyphs");

        let gid = result.get_glyph_index("simple_transform_again").unwrap();
        let glyph_data = result.glyphs();
        let glyphs = glyph_data.read();
        let Some(glyf::Glyph::Composite(glyph)) = &glyphs[gid as usize] else {
            panic!("Expected a composite");
        };

        let components: Vec<_> = glyph.components().collect();
        assert_eq!(2, components.len(), "{components:#?}");
        assert_component_transform(&components[0], [2.0, 0.0, 0.0, 1.5, 50.0, 50.0]);
        assert_component_transform(&components[1], [1.5, 0.0, 0.0, 2.0, 50.0, 50.0]);

        // Have ye bbox?
        assert_eq!(
            [425, 125, 800, 250],
            [glyph.x_min(), glyph.y_min(), glyph.x_max(), glyph.y_max()]
        );
    }

    #[test]
    fn eliminate_2x2_transforms() {
        let result = TestCompile::compile("glyphs2/Component.glyphs", |mut args| {
            args.flags
                .set(Flags::DECOMPOSE_TRANSFORMED_COMPONENTS, true);
            args
        });

        let glyph_data = result.glyphs();
        let glyphs = glyph_data.read();

        // Not an identity 2x2, should be simplified
        let Some(glyf::Glyph::Simple(..)) =
            &glyphs[result.get_glyph_index("simple_transform_again").unwrap() as usize]
        else {
            panic!("Expected a simple glyph");
        };

        // Identity 2x2, should be left as a component
        let Some(glyf::Glyph::Composite(..)) =
            &glyphs[result.get_glyph_index("translate_only").unwrap() as usize]
        else {
            panic!("Expected a composite glyph");
        };
    }

    #[test]
    fn decompose_all_components() {
        let result = TestCompile::compile("glyphs2/Component.glyphs", |mut args| {
            args.flags.set(Flags::DECOMPOSE_COMPONENTS, true);
            args
        });

        // We expect ALL composite glyphs to be simplified with --decompose-components
        let glyph_data = result.glyphs();
        for (i, glyph) in glyph_data.read().iter().enumerate() {
            let Some(glyf::Glyph::Simple(_)) = glyph else {
                panic!("Expected a simple glyph at index {i}");
            };
        }
    }

    #[test]
    fn decompose_components_filter_include_list() {
        let temp_dir = copy_source("HVVAR/SingleModel_Direct");
        let mut src = temp_dir.path().to_path_buf();

        let lib_file = src.join("SingleModelDirect-Regular.ufo/lib.plist");
        let lib = fs::read_to_string(&lib_file).unwrap().replacen(
            "<dict>",
            r#"<dict>
    <key>com.github.googlei18n.ufo2ft.filters</key>
    <array>
      <dict>
        <key>name</key>
        <string>decomposeComponents</string>
        <key>pre</key>
        <true/>
        <key>include</key>
        <array>
          <string>Aacute</string>
        </array>
      </dict>
      <dict>
        <key>name</key>
        <string>flattenComponents</string>
      </dict>
    </array>"#,
            1,
        );
        fs::write(&lib_file, lib).unwrap();

        src.push("SingleModelDirect.designspace");
        let mut result = TestCompile::new(src.to_str().unwrap(), |o| o);
        result.run();

        assert!(
            matches!(result.read_be_glyph("Aacute"), RawGlyph::Simple(_)),
            "Aacute is in the include list and should be decomposed"
        );
        assert!(
            matches!(result.read_be_glyph("Agrave"), RawGlyph::Composite(_)),
            "Agrave is not in the include list and should stay a composite"
        );
    }

    #[test]
    fn writes_cmap() {
        let result = TestCompile::compile_source("glyphs2/Component.glyphs");

        let raw_cmap = dump_table(result.be_context.cmap.get().as_ref()).unwrap();
        let font_data = FontData::new(&raw_cmap);
        let cmap = Cmap::read(font_data).unwrap();

        assert!(!cmap.encoding_records().is_empty());
        for encoding_record in cmap.encoding_records() {
            let CmapSubtable::Format4(cmap4) = encoding_record.subtable(font_data).unwrap() else {
                panic!("Wrong subtable {encoding_record:#?}");
            };

            // Hopefully we find the codepoints in the .glyphs file, with glyph ids based on order in that file
            let cp_and_gid: Vec<(u16, u16)> = cmap4
                .start_code()
                .iter()
                .zip(cmap4.end_code())
                .zip(cmap4.id_delta())
                .filter_map(|((start, end), id_delta)| {
                    let start = start.get();
                    let end = end.get();
                    if (start, end) == (0xFFFF, 0xFFFF) {
                        return None;
                    }
                    Some((start, end, id_delta.get()))
                })
                .flat_map(|(start, end, id_delta)| {
                    (start..=end)
                        .map(move |cp| (cp, (cp as i32 + id_delta as i32).try_into().unwrap()))
                })
                .collect();
            assert_eq!(
                vec![
                    (0x002C, 2),
                    (0x002E, 1),
                    (0x0030, 3),
                    (0x031, 4),
                    (0x032, 5),
                    (0x033, 6)
                ],
                cp_and_gid,
                "start {:?}\nend {:?}id_delta {:?}",
                cmap4.start_code(),
                cmap4.end_code(),
                cmap4.id_delta()
            );
        }
    }

    // (codepoint, selector, glyph name or None for the default glyph), in subtable order
    fn variant_mappings(result: &TestCompile) -> Vec<(u32, u32, Option<GlyphName>)> {
        use write_fonts::read::tables::cmap::MapVariant;
        let font = result.font();
        font.charmap()
            .variant_mappings()
            .map(|(codepoint, selector, variant)| {
                let name = match variant {
                    MapVariant::UseDefault => None,
                    MapVariant::Variant(gid) => {
                        Some(result.get_glyph_name(gid.try_into().unwrap()).unwrap())
                    }
                };
                (codepoint, selector, name)
            })
            .collect()
    }

    #[test]
    fn cmap_format_14_from_ufo_lib() {
        let result = TestCompile::compile_source("UnicodeVariationSequences.ufo");
        assert_eq!(
            variant_mappings(&result),
            vec![
                (0x7C, 0xFE00, Some("bar.uv001".into())),
                (0x1F170, 0xFE0E, Some("u1F170.text".into())),
                (0x2B, 0xFE0F, None),
                (0x7C, 0xFE0F, None),
                (0x1F170, 0xFE0F, None),
                (0x20, 0xE0100, None),
            ]
        );
        // the base mappings are unaffected
        let font = result.font();
        let charmap = font.charmap();
        assert_eq!(
            [0x20u32, 0x2B, 0x7C, 0x1F170].map(|cp| charmap.map(cp).map(|gid| gid.to_u32())),
            [Some(1), Some(3), Some(2), Some(5)]
        );
    }

    #[test]
    fn cmap_format_14_from_glyph_names() {
        let result = TestCompile::compile_source("glyphs3/UnicodeVariationSequences.glyphs");
        assert_eq!(
            variant_mappings(&result),
            vec![
                (0x61, 0xFE00, Some("a.uv001".into())),
                (0x62, 0xFE0F, Some("b.uv016".into())),
                (0x61, 0xE0100, Some("a.uv017".into())),
            ]
        );
    }

    #[test]
    fn no_cmap_format_14_without_sequences() {
        let result = TestCompile::compile_source("glyphs2/Component.glyphs");
        assert!(variant_mappings(&result).is_empty());
        let raw_cmap = dump_table(result.be_context.cmap.get().as_ref()).unwrap();
        let cmap = Cmap::read(FontData::new(&raw_cmap)).unwrap();
        assert!(cmap.encoding_records().iter().all(|r| r.encoding_id() != 5));
    }

    /// When instances disagree on codepoints, we use the default master's codepoints.
    /// This must not produce a cmap conflict (duplicate mappings or missing entries).
    #[test]
    fn codepoint_mismatch_uses_default_in_cmap() {
        // default has U+007C for "bar", non-default has U+00A6
        let result =
            TestCompile::compile_source("codepoint_mismatch/codepoint_mismatch.designspace");
        let font = result.font();
        let cmap = font.cmap().unwrap();

        // U+007C (from default) should map to the "bar" glyph
        assert!(
            cmap.map_codepoint(0x007Cu32).is_some(),
            "U+007C from default master should be in cmap"
        );
        // U+00A6 (from non-default only) should NOT be in cmap
        assert_eq!(
            None,
            cmap.map_codepoint(0x00A6u32),
            "U+00A6 from non-default master should not be in cmap"
        );
    }

    #[test]
    fn hmtx_of_one() {
        let result = TestCompile::compile_source("glyphs2/NotDef.glyphs");

        let raw_hmtx = result.be_context.hmtx.get();
        let hmtx = Hmtx::read(FontData::new(&raw_hmtx), 1).unwrap();
        assert_eq!(
            vec![(600, 250)],
            hmtx.h_metrics()
                .iter()
                .map(|m| (m.advance.get(), m.side_bearing.get()))
                .collect::<Vec<_>>()
        );
        assert!(hmtx.left_side_bearings().is_empty());
    }

    #[test]
    fn metrics_and_limits_of_mono() {
        let result = TestCompile::compile_source("glyphs2/Mono.glyphs");

        let hhea = result.be_context.hhea.get();
        assert_eq!(1, hhea.number_of_h_metrics);
        assert_eq!(175, hhea.min_left_side_bearing.to_i16());
        assert_eq!(50, hhea.min_right_side_bearing.to_i16());
        assert_eq!(375, hhea.x_max_extent.to_i16());
        assert_eq!(425, hhea.advance_width_max.to_u16());

        let maxp = result.be_context.maxp.get();
        assert_eq!(3, maxp.num_glyphs);
        assert_eq!(Some(4), maxp.max_points);
        assert_eq!(Some(1), maxp.max_contours);

        let raw_hmtx = result.be_context.hmtx.get();
        let hmtx = Hmtx::read(FontData::new(&raw_hmtx), hhea.number_of_h_metrics).unwrap();
        assert_eq!(
            vec![(425, 175)],
            hmtx.h_metrics()
                .iter()
                .map(|m| (m.advance.get(), m.side_bearing.get()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            vec![200, 225],
            hmtx.left_side_bearings()
                .iter()
                .map(|m| m.get())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn wght_var_has_expected_tables() {
        let result = TestCompile::compile_source("wght_var.designspace");
        let font = result.font();

        assert_eq!(
            vec![
                Tag::new(b"GDEF"),
                Tag::new(b"GPOS"),
                Tag::new(b"GSUB"),
                Tag::new(b"HVAR"),
                Tag::new(b"MVAR"),
                Tag::new(b"OS/2"),
                Tag::new(b"STAT"),
                Tag::new(b"cmap"),
                Tag::new(b"fvar"),
                Tag::new(b"glyf"),
                Tag::new(b"gvar"),
                Tag::new(b"head"),
                Tag::new(b"hhea"),
                Tag::new(b"hmtx"),
                Tag::new(b"loca"),
                Tag::new(b"maxp"),
                Tag::new(b"name"),
                Tag::new(b"post"),
            ],
            font.table_directory
                .table_records()
                .iter()
                .map(|tr| tr.tag())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn compile_mov_xy_and_move_around() {
        let result = TestCompile::compile_source("mov_xy.designspace");
        let font = result.font();
        // Confirm movx then movy
        assert_eq!(
            vec!["movx", "movy"],
            font.fvar()
                .unwrap()
                .axes()
                .unwrap()
                .iter()
                .map(|a| a.axis_tag.get().to_string())
                .collect::<Vec<_>>()
        );

        // Confirm movement on axes has the intended effect
        assert_eq!(
            vec![
                Rect::new(50.0, 50.0, 150.0, 150.0),   // default
                Rect::new(850.0, 50.0, 950.0, 150.0),  // movx max
                Rect::new(50.0, 850.0, 150.0, 950.0),  // movy max
                Rect::new(850.0, 850.0, 950.0, 950.0), // movx and movy max
            ],
            vec![
                cbox_of_char(0x2e, &font, vec![0.0, 0.0]),
                cbox_of_char(0x2e, &font, vec![1.0, 0.0]),
                cbox_of_char(0x2e, &font, vec![0.0, 1.0]),
                cbox_of_char(0x2e, &font, vec![1.0, 1.0]),
            ]
        )
    }

    fn cbox_of_char(ch: u32, font: &FontRef, coords: Vec<f32>) -> Rect {
        let gid = Charmap::new(font).map(ch).unwrap();

        let mut bp = CboxPen::new();
        let coords = coords
            .into_iter()
            .map(F2Dot14::from_f32)
            .collect::<Vec<_>>();
        font.outline_glyphs()
            .get(gid)
            .unwrap()
            .draw(
                DrawSettings::unhinted(Size::new(1000.0), coords.as_slice()),
                &mut bp,
            )
            .unwrap();
        bp.cbox().unwrap()
    }

    struct CboxPen {
        last_move: Point,
        bounds: Option<Rect>,
    }

    impl CboxPen {
        fn new() -> Self {
            Self {
                last_move: Default::default(),
                bounds: None,
            }
        }

        fn cbox(self) -> Option<Rect> {
            self.bounds
        }

        fn update_bounds(&mut self, x: f32, y: f32) {
            let pt = Point::new(x as f64, y as f64);
            self.bounds = Some(match self.bounds {
                None => Rect::from_points(pt, pt),
                Some(bounds) => bounds.union_pt(pt),
            });
        }
    }

    impl skrifa::outline::OutlinePen for CboxPen {
        fn move_to(&mut self, x: f32, y: f32) {
            self.last_move = Point::new(x as f64, y as f64);
            self.update_bounds(x, y);
        }

        fn line_to(&mut self, x: f32, y: f32) {
            self.update_bounds(x, y);
        }

        fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
            self.update_bounds(cx0, cy0);
            self.update_bounds(x, y);
        }

        fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
            self.update_bounds(cx0, cy0);
            self.update_bounds(cx1, cy1);
            self.update_bounds(x, y);
        }

        fn close(&mut self) {
            // nop
        }
    }

    fn axes(font: &FontRef) -> Vec<(Tag, f32, f32, f32)> {
        font.fvar()
            .unwrap()
            .axes()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a.axis_tag(),
                    a.min_value.get().to_f64() as f32,
                    a.default_value.get().to_f64() as f32,
                    a.max_value.get().to_f64() as f32,
                )
            })
            .collect::<Vec<_>>()
    }

    #[test]
    fn compile_generates_notdef() {
        let result = TestCompile::compile_source("glyphs2/WghtVar.glyphs");

        assert!(
            !result
                .fe_context
                .preliminary_glyph_order
                .get()
                .contains(&GlyphName::NOTDEF)
        );
        assert_eq!(
            Some(GlyphId16::NOTDEF),
            result
                .fe_context
                .glyph_order
                .get()
                .glyph_id(&GlyphName::NOTDEF)
        );

        let font = result.font();

        // Character 0x0000 (NULL) != '.notdef' glyph, and neither are any other
        // characters actually, because '.notdef' (glyph index 0) means the absence
        // of a character-to-glyph mapping:
        // https://github.com/googlefonts/fontc/pull/423/files#r1309257127
        // https://learn.microsoft.com/en-us/typography/opentype/spec/cmap#overview
        assert_eq!(None, font.cmap().unwrap().map_codepoint(0u32));
    }

    // https://github.com/googlefonts/fontc/issues/2334
    #[test]
    fn compile_replaces_unexported_notdef() {
        let result = TestCompile::compile_source("glyphs3/UnexportedNotdef.glyphs");

        assert_eq!(
            Some(GlyphId16::NOTDEF),
            result
                .fe_context
                .glyph_order
                .get()
                .glyph_id(&GlyphName::NOTDEF)
        );
        // the source's empty .notdef isn't exported, so we generate one
        // (8 points, 2 contours) in its place
        let glyphs = result.glyphs();
        let Some(glyf::Glyph::Simple(notdef)) = &glyphs.read()[0] else {
            panic!("expected a simple .notdef");
        };
        assert_eq!((8, 2), (notdef.num_points(), notdef.number_of_contours()));
    }

    #[test]
    fn compile_glyphs_font_with_weight_axis() {
        let result = TestCompile::compile_source("glyphs2/WghtVar.glyphs");
        let font = result.font();

        assert_eq!(vec![(Tag::new(b"wght"), 400.0, 400.0, 700.0)], axes(&font),);

        assert_eq!(
            vec![
                GlyphId16::new(1),
                GlyphId16::new(2),
                GlyphId16::new(3),
                GlyphId16::new(6),
            ],
            [0x20, 0x21, 0x2d, 0x3d]
                .iter()
                .map(|cp| font.cmap().unwrap().map_codepoint(*cp as u32).unwrap())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn compile_glyphs_font_with_avar() {
        let result = TestCompile::compile_source("glyphs2/WghtVar_Avar.glyphs");
        let font = result.font();
        // Default 400 is important, it means we found the index of Regular
        assert_eq!(vec![(Tag::new(b"wght"), 300.0, 400.0, 700.0)], axes(&font),);

        let axis_maps: Vec<_> = font
            .avar()
            .unwrap()
            .axis_segment_maps()
            .iter()
            .map(|m| m.unwrap())
            .map(|m| {
                m.axis_value_maps()
                    .iter()
                    .map(|e| (e.from_coordinate().to_f32(), e.to_coordinate().to_f32()))
                    .collect::<Vec<_>>()
            })
            .collect();

        // 0 is 400, 1 is 700, .33 => .66 is mapping 500 => 600 as per instance definition
        assert_eq!(
            vec![vec![
                (-1.0, -1.0),
                (0.0, 0.0),
                (0.333313, 0.666687),
                (1.0, 1.0)
            ]],
            axis_maps
        );
    }

    #[rstest]
    #[case("axis.designspace")]
    #[case("axis.glyphs")]
    fn mapped_axis_uses_user_direction(#[case] source: &str) {
        // Three masters sit at design values 23, 28 and 38.
        // Normalized signs must follow the user axis even when those values decrease.
        let result = TestCompile::compile_source(&format!("decreasing_axis/{source}"));
        let font = result.font();
        let axis = &font.fvar().unwrap().axes().unwrap()[0];
        assert_eq!(
            (9.0, 144.0, 144.0),
            (
                axis.min_value().to_f64(),
                axis.default_value().to_f64(),
                axis.max_value().to_f64()
            )
        );

        let avar = font.avar().unwrap();
        let mapping = avar.axis_segment_maps().get(0).unwrap().unwrap();
        let mapping: Vec<_> = mapping
            .axis_value_maps()
            .iter()
            .map(|m| (m.from_coordinate(), m.to_coordinate()))
            .collect();
        let f2dot14 = F2Dot14::from_f64;
        assert_eq!(
            [
                (-1.0, -1.0),
                (-102.0 / 135.0, -2.0 / 3.0),
                (-72.0 / 135.0, -1.0 / 3.0),
                (0.0, 0.0),
                (1.0, 1.0)
            ]
            .into_iter()
            .map(|(from, to)| (f2dot14(from), f2dot14(to)))
            .collect::<Vec<_>>(),
            mapping
        );

        let gvar = font.gvar().unwrap();
        let data = gvar
            .glyph_variation_data(result.get_gid("bar").into())
            .unwrap()
            .unwrap();
        let mut peaks: Vec<_> = data.tuples().map(|t| t.peak().get(0).unwrap()).collect();
        peaks.sort();
        assert_eq!(vec![f2dot14(-1.0), f2dot14(-1.0 / 3.0)], peaks);
    }

    #[rstest]
    #[case("axis.designspace", -2.0/3.0, -1.0/3.0, None)]
    #[case("axis.designspace", -1.0, -1.0/3.0, Some(" maximum=\"33\""))]
    #[case("axis.designspace", -2.0/3.0, 0.0, Some(" minimum=\"28\""))]
    #[case("axis.glyphs", -2.0/3.0, -1.0/3.0, None)]
    #[case("axis.glyphs", -1.0, -1.0/3.0, Some("max = 33;"))]
    #[case("axis.glyphs", -2.0/3.0, 0.0, Some("min = 28;"))]
    fn decreasing_axis_rule_bounds(
        #[case] source: &str,
        #[case] min: f64,
        #[case] max: f64,
        #[case] omit_bound: Option<&str>,
    ) {
        let temp = tempdir().unwrap();
        let source = testdata_dir()
            .join("decreasing_axis")
            .join(source)
            .canonicalize()
            .unwrap();
        let source = if let Some(bound) = omit_bound {
            // Reuse the sources for open-ended rules and brackets.
            let text = fs::read_to_string(&source).unwrap().replace(bound, "");
            let text = text.replace(
                "filename=\"../",
                &format!(
                    "filename=\"{}/",
                    testdata_dir().canonicalize().unwrap().display()
                ),
            );
            let path = temp.path().join(source.file_name().unwrap());
            fs::write(&path, text).unwrap();
            path
        } else {
            source
        };
        let result = TestCompile::compile_source(source.to_str().unwrap());
        let font = result.font();
        let gsub = font.gsub().unwrap();
        let variations = gsub.feature_variations().unwrap().unwrap();
        let records = variations.feature_variation_records();
        assert_eq!(records.len(), 1);
        let conditions = records[0]
            .condition_set(variations.offset_data())
            .unwrap()
            .unwrap();
        let condition = conditions.conditions().get(0).unwrap();
        let write_fonts::read::tables::layout::Condition::Format1AxisRange(condition) = condition
        else {
            panic!("expected axis range condition");
        };
        assert_eq!(
            (F2Dot14::from_f64(min), F2Dot14::from_f64(max)),
            (
                condition.filter_range_min_value(),
                condition.filter_range_max_value()
            )
        );
    }

    /// Instance Axis Location may override a master's Axis Location for the same user value.
    /// <https://github.com/googlefonts/fontc/issues/1866>
    #[test]
    fn instance_axis_location_overrides_master() {
        let result =
            TestCompile::compile_source("glyphs3/WghtVar_AxisLocation_InstanceOverride.glyphs");
        let font = result.font();

        let axis_maps: Vec<_> = font
            .avar()
            .unwrap()
            .axis_segment_maps()
            .iter()
            .map(|m| m.unwrap())
            .map(|m| {
                m.axis_value_maps()
                    .iter()
                    .map(|e| (e.from_coordinate().to_f32(), e.to_coordinate().to_f32()))
                    .collect::<Vec<_>>()
            })
            .collect();

        // Modeled on SUSE-Italic.glyphs (https://github.com/googlefonts/fontc/issues/1866):
        // Masters: Thin(100→100), ExtraBold(800→800), Black(1000→1000).
        // The ExtraBold *instance* redefines user=800 → design=780 (not 800).
        // Normalized (default=100, max=1000): user 0.7778 should map to design 0.7556
        // (not 0.7778 as it would if the instance override were silently dropped).
        assert_eq!(
            vec![vec![
                (-1.0, -1.0),
                (0.0, 0.0),
                (0.777771, 0.7555542),
                (1.0, 1.0)
            ]],
            axis_maps
        );
    }

    #[test]
    fn compile_writes_only_the_font() {
        let result = TestCompile::compile_source("glyphs2/WghtVar.glyphs");

        let outputs = fs::read_dir(result.temp.path())
            .unwrap()
            .map(|e| {
                e.unwrap()
                    .path()
                    .strip_prefix(result.temp.path())
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(vec![Path::new("font.ttf")], outputs);
    }

    /// Strip the build-dependent ";fontc <version>" tag that fontc stamps onto
    /// the version string (name ID 5), so tests can assert stable values.
    /// See https://github.com/googlefonts/fontc/issues/2048
    fn strip_fontc_version_tag(s: &str) -> &str {
        s.split_once(";fontc ").map_or(s, |(head, _)| head)
    }

    fn resolve_name(name: &Name, id: NameId) -> Option<String> {
        name.name_record().iter().find_map(|nr| {
            (nr.name_id() == id).then(|| {
                let resolved = nr
                    .string(name.string_data())
                    .unwrap()
                    .chars()
                    .collect::<String>();
                strip_fontc_version_tag(&resolved).to_string()
            })
        })
    }

    #[test]
    fn standard_axis_names() {
        // test that we match fonttools' naming of standard axes
        // https://github.com/googlefonts/fontc/issues/1020
        let result = TestCompile::compile_source("glyphs3/StandardAxisNames.glyphs");
        let static_metadata = result.fe_context.static_metadata.get();

        assert_eq!(
            vec![
                "weight".to_string(),
                "width".to_string(),
                "italic".to_string(),
                "slant".to_string(),
                "optical".to_string(),
                "foobarbaz".to_string(),
            ],
            static_metadata
                .axes
                .iter()
                .map(|axis| axis.name.clone())
                .collect::<Vec<_>>()
        );

        let font = result.font();
        let name = font.name().unwrap();
        let fvar = font.fvar().unwrap();

        assert_eq!(
            vec![
                "Weight".to_string(),
                "Width".to_string(),
                "Italic".to_string(),
                "Slant".to_string(),
                "Optical Size".to_string(),
                // This axis is not 'standard' so its UI label was not renamed
                "foobarbaz".to_string(),
            ],
            fvar.axes()
                .unwrap()
                .iter()
                .map(|axis| resolve_name(&name, axis.axis_name_id()).unwrap())
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn custom_english_ui_label_name() {
        // The 'weight' axis has a custom `<labelname xml:lang="en">Heaviness</labelname>`;
        // we expect this to be used for the axis name for UI purposes (fvar, STAT).
        let result = TestCompile::compile_source("wght_var_axis_label_names.designspace");
        let static_metadata = result.fe_context.static_metadata.get();

        assert_eq!(
            vec!["weight".to_string()],
            static_metadata
                .axes
                .iter()
                .map(|axis| axis.name.clone())
                .collect::<Vec<_>>()
        );

        let font = result.font();
        let name = font.name().unwrap();
        let fvar = font.fvar().unwrap();

        assert_eq!(
            vec!["Heaviness".to_string()],
            fvar.axes()
                .unwrap()
                .iter()
                .map(|axis| resolve_name(&name, axis.axis_name_id()).unwrap())
                .collect::<Vec<_>>()
        );

        let stat = font.stat().unwrap();

        assert_eq!(
            vec!["Heaviness".to_string()],
            stat.design_axes()
                .unwrap()
                .iter()
                .map(|axis| resolve_name(&name, axis.axis_name_id()).unwrap())
                .collect::<Vec<_>>()
        )
    }

    /// (tag, min, default, max) for each fvar axis.
    fn fvar_axes(font: &FontRef) -> Vec<(Tag, f64, f64, f64)> {
        font.fvar()
            .unwrap()
            .axes()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a.axis_tag(),
                    a.min_value().to_f64(),
                    a.default_value().to_f64(),
                    a.max_value().to_f64(),
                )
            })
            .collect()
    }

    /// A source that names an axis in its "Axes" custom parameter keeps that axis even
    /// when nothing moves along it, and so must we.
    ///
    /// <https://github.com/googlefonts/fontc/issues/1990>
    #[test]
    fn point_axis_the_source_asked_for_reaches_the_font() {
        let compile = TestCompile::compile_source("glyphs2/WghtVar_PointAxis.glyphs");
        let font = compile.font();

        assert_eq!(
            vec![
                (Tag::new(b"wght"), 400.0, 400.0, 700.0),
                (Tag::new(b"ital"), 0.0, 0.0, 0.0),
            ],
            fvar_axes(&font)
        );
        // ...in STAT and name too, and with an identity avar segment
        assert_eq!(
            vec![Tag::new(b"wght"), Tag::new(b"ital")],
            font.stat()
                .unwrap()
                .design_axes()
                .unwrap()
                .iter()
                .map(|a| a.axis_tag())
                .collect::<Vec<_>>()
        );
        let name = font.name().unwrap();
        assert!(
            font.fvar()
                .unwrap()
                .axes()
                .unwrap()
                .iter()
                .any(|a| resolve_name(&name, a.axis_name_id()).as_deref() == Some("Italic"))
        );
    }

    /// A Glyphs 2 source has three axis slots whether it wants them or not. The ones
    /// it never touched are not axes.
    #[test]
    fn inert_axes_the_source_never_named_are_dropped() {
        let compile = TestCompile::compile_source("glyphs2/WghtVar_ImplicitAxes.glyphs");
        assert_eq!(
            vec![(Tag::new(b"wght"), 400.0, 400.0, 700.0)],
            fvar_axes(&compile.font())
        );
    }

    fn assert_named_instances(source: &str, expected: Vec<(String, Vec<(&str, f64)>)>) {
        let result = TestCompile::compile_source(source);
        let font = result.font();

        let name = font.name().unwrap();
        let fvar = font.fvar().unwrap();
        let axis_names: Vec<_> = fvar
            .axes()
            .unwrap()
            .iter()
            .map(|axis| resolve_name(&name, axis.axis_name_id()).unwrap())
            .collect();
        let instances = fvar.instances().unwrap();

        assert_eq!(
            expected,
            instances
                .iter()
                .map(|i| i.unwrap())
                .map(|inst| (
                    resolve_name(&name, inst.subfamily_name_id)
                        .unwrap_or_else(|| format!("{:?}", inst.subfamily_name_id)),
                    inst.coordinates
                        .iter()
                        .enumerate()
                        .map(|(i, coord)| { (axis_names[i].as_str(), coord.get().to_f64()) })
                        .collect(),
                ))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn compile_named_instances_from_glyphs() {
        assert_named_instances(
            "glyphs3/WghtVar_Instances.glyphs",
            vec![
                ("Regular".to_string(), vec![("Weight", 400.0)]),
                ("Bold".to_string(), vec![("Weight", 700.0)]),
            ],
        );
    }

    #[test]
    fn compile_named_instances_from_designspace() {
        assert_named_instances(
            "wght_var.designspace",
            vec![
                ("Regular".to_string(), vec![("Weight", 400.0)]),
                ("Bold".to_string(), vec![("Weight", 700.0)]),
            ],
        );
    }

    #[test]
    fn compile_named_instances_from_fontra() {
        assert_named_instances(
            "fontra/vertical.fontra",
            vec![
                ("Regular".to_string(), vec![("Weight", 400.0)]),
                ("Bold".to_string(), vec![("Weight", 700.0)]),
            ],
        );
        // The only labels of MutatorSans are on the pinned italic axis.
        assert_named_instances(
            "fontra/MutatorSans.fontra",
            vec![(
                "Regular".to_string(),
                vec![("Weight", 100.0), ("Width", 0.0)],
            )],
        );
    }

    #[test]
    fn compile_named_instances_from_designspace_with_stylename_attrs() {
        assert_named_instances(
            "wght_var_instance_stylename.designspace",
            vec![
                ("Foo".to_string(), vec![("Weight", 400.0)]),
                ("Bar".to_string(), vec![("Weight", 700.0)]),
            ],
        );
    }

    fn assert_fs_selection(source: &str, expected: SelectionFlags) {
        let result = TestCompile::compile_source(source);
        let font = result.font();
        let os2 = font.os2().unwrap();
        assert_eq!(expected, os2.fs_selection());
    }

    #[test]
    fn wght_var_fs_selection() {
        assert_fs_selection(
            "glyphs3/WghtVar.glyphs",
            SelectionFlags::REGULAR | SelectionFlags::USE_TYPO_METRICS | SelectionFlags::WWS,
        );
    }

    #[test]
    fn static_bold_italic_fs_selection() {
        assert_fs_selection(
            "glyphs3/StaticBoldItalic.glyphs",
            SelectionFlags::BOLD | SelectionFlags::ITALIC,
        );
    }

    #[test]
    fn static_export_metadata_reaches_font_tables() {
        // #1874: the one static instance supplies metadata, while the master
        // supplies glyphs. Expected values also match fontmake -i -o ttf.
        // The fixture's font has preferred family/subfamily names and vendor
        // DUCK, its master strikeout size and underline position parameters.
        // The "Heavy Condensed" instance has weight class 800 and width class 3,
        // and parameters for family name, PostScript name, a blank vendor,
        // PANOSE, strikeout and underline. Its isBold/isItalic flags (italic,
        // not bold) deliberately disagree with its name and weight class, to
        // show the style bits come from the flags alone.
        let result = TestCompile::compile_source("static_export_metadata.glyphs");
        let font = result.font();
        let names = font.name().unwrap();
        for (id, expected) in [
            (1, "Export Family Heavy Condensed"),
            (2, "Italic"),
            (4, "Inherited Preferred Family Inherited Preferred Style"),
            (6, "ExportFamily-HeavyCondensed"),
            (16, "Inherited Preferred Family"),
            (17, "Inherited Preferred Style"),
        ] {
            assert_eq!(
                resolve_name(&names, NameId::new(id)).as_deref(),
                Some(expected)
            );
        }
        let os2 = font.os2().unwrap();
        assert_eq!(os2.ach_vend_id(), Tag::new(b"    "));
        assert_eq!(
            resolve_name(&names, NameId::UNIQUE_ID).as_deref(),
            Some("1.000;    ;ExportFamily-HeavyCondensed")
        );
        assert_eq!((os2.us_weight_class(), os2.us_width_class()), (800, 3));
        // A heavy weight class does not imply style-linked bold.
        assert_eq!(os2.fs_selection(), SelectionFlags::ITALIC);
        assert_eq!(font.head().unwrap().mac_style().bits(), 2);
        assert_eq!(os2.panose_10(), &[2, 11, 8, 3, 2, 2, 3, 2, 2, 4]);
        assert_eq!(
            (os2.y_strikeout_size(), os2.y_strikeout_position()),
            (67, 345)
        );
        let post = font.post().unwrap();
        assert_eq!(post.underline_position().to_i16(), -123);
        assert_eq!(post.underline_thickness().to_i16(), 89);
        assert_eq!(
            font.hmtx().unwrap().h_metrics()[result.get_gid("space").to_u32() as usize].advance(),
            200
        );
        assert!(font.fvar().is_err());
        assert!(font.gvar().is_err());
        assert!(font.hvar().is_err());
    }

    #[rstest]
    // The Glyphs 2 styleMapFamilyName instance parameter
    #[case("static_export_style_map_family.glyphs")]
    // The Glyphs 3 styleMapFamilyNames instance property
    #[case("static_export_style_map_family_glyphs3.glyphs")]
    fn static_export_style_map_family_name_is_name_id_1(#[case] source: &str) {
        // The instance's style map family name is name ID 1 as written, ahead
        // of the family + linkStyle name it would otherwise get, while IDs 4,
        // 6, 16 and 17 keep the family and instance names. Expected values
        // match Glyphs 3.5 and fontmake -i -o ttf.
        let result = TestCompile::compile_source(source);
        let font = result.font();
        let names = font.name().unwrap();
        for (id, expected) in [
            (1, "Style Map Family"),
            (2, "Regular"),
            (4, "Master Family Display"),
            (6, "MasterFamily-Display"),
            (16, "Master Family"),
            (17, "Display"),
        ] {
            assert_eq!(
                resolve_name(&names, NameId::new(id)).as_deref(),
                Some(expected),
                "name ID {id}"
            );
        }
    }

    #[test]
    fn static_export_localized_names_reach_name_table() {
        // The full rules are tested in glyphs2fontir; this checks the
        // records land in the binary as Windows Unicode BMP records.
        let result = TestCompile::compile_source("glyphs3/StaticExportLocalizedNames.glyphs");
        let font = result.font();
        let names = font.name().unwrap();
        let record = |id: u16, lang: u16| {
            names.name_record().iter().find_map(|nr| {
                (nr.name_id() == NameId::new(id)
                    && nr.platform_id() == 3
                    && nr.encoding_id() == 1
                    && nr.language_id() == lang)
                    .then(|| nr.string(names.string_data()).unwrap().to_string())
            })
        };
        assert_eq!(record(1, 0x0407).as_deref(), Some("Export Familie Display"));
        assert_eq!(record(16, 0x0411).as_deref(), Some("エクスポート"));
        assert_eq!(record(17, 0x0407).as_deref(), Some("Anzeige"));
        assert_eq!(record(9, 0x040C).as_deref(), Some("Export Designeur"));
        assert_eq!(record(1, 0x0409).as_deref(), Some("Export Family Display"));
    }

    #[rstest]
    #[case("Example Regular", "Example", "Regular", 400)]
    #[case("Example Bold", "Example", "Bold", 700)]
    #[case("Example B1 Regular", "Example B1", "Regular", 400)]
    fn static_instance_selected_by_full_name(
        #[case] instance: &str,
        #[case] family: &str,
        #[case] subfamily: &str,
        #[case] weight: u16,
    ) {
        // Several active static instances: --instance picks one by
        // "{family} {name}", as fontmake -i matches glyphsLib's instance names.
        let mut result = TestCompile::new_with_source_options(
            "static_export_instances.glyphs",
            &SourceOptions {
                instance: Some(instance.to_string()),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        let font = result.font();
        let names = font.name().unwrap();
        assert_eq!(
            resolve_name(&names, NameId::FAMILY_NAME).as_deref(),
            Some(family)
        );
        assert_eq!(
            resolve_name(&names, NameId::SUBFAMILY_NAME).as_deref(),
            Some(subfamily)
        );
        assert_eq!(font.os2().unwrap().us_weight_class(), weight);
    }

    #[test]
    fn instance_unsupported_for_other_sources() {
        let input = Input::new(&testdata_dir().join("fontra/2glyphs.fontra")).unwrap();
        let result = input.create_source(&SourceOptions {
            instance: Some("2glyphs Regular".to_string()),
            ..Default::default()
        });
        assert!(
            matches!(result, Err(Error::InstanceUnsupported)),
            "{:?}",
            result.err()
        );
    }

    fn gdef_class_and_advance(compile: &TestCompile, name: &str) -> (Option<u32>, u16) {
        let font = compile.font();
        let gid = compile.get_gid(name);
        let class = font
            .gdef()
            .ok()
            .and_then(|gdef| gdef.glyph_class_def())
            .map(|classdef| classdef.unwrap().get(gid));
        let advance = font.hmtx().unwrap().advance(gid.into()).unwrap();
        (class, advance)
    }

    fn compile_with_glyph_data(source: &str, glyph_data: &[&str]) -> TestCompile {
        let glyph_data: Vec<_> = glyph_data
            .iter()
            .map(|path| testdata_dir().join(path))
            .collect();
        let mut result = TestCompile::new_with_source_options(
            source,
            &SourceOptions {
                glyph_data,
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        result
    }

    #[test]
    fn glyph_data_overrides_bundled_data() {
        let compile = TestCompile::compile_source("glyphs3/GlyphDataOverrides.glyphs");
        // no GlyphData knowledge of 'foo', so no class
        assert_eq!(gdef_class_and_advance(&compile, "foo"), (Some(0), 600));

        // the gftools basic_family_glyphs_glyphData case: 'foo' becomes a mark
        let compile =
            compile_with_glyph_data("glyphs3/GlyphDataOverrides.glyphs", &["glyphdata/foo.xml"]);
        assert_eq!(gdef_class_and_advance(&compile, "foo"), (Some(3), 0));
    }

    #[test]
    fn glyph_data_requires_glyphs_source() {
        let input = Input::new(
            &testdata_dir().join("designspace_from_glyphs/IntermediateLayer.designspace"),
        )
        .unwrap();
        let result = input.create_source(&SourceOptions {
            glyph_data: vec![testdata_dir().join("glyphdata/foo.xml")],
            ..Default::default()
        });
        assert!(matches!(result, Err(Error::GlyphDataRequiresGlyphsSource)));
    }

    // "Bag of statics" (#1288): the masters are incompatible ('a' is a square
    // in Regular and a triangle in Bold), and each instance is on a master
    // ("Regular" only on Weight; nothing varies along Width). Only Bold's 'a'
    // has an anchor, which makes it a base glyph there; fontmake would class
    // glyphs by the default master's anchors in every instance.
    #[rstest]
    #[case("Bag Of Statics Regular", (4, 1), 500, 500, 400, 0)]
    #[case("Bag Of Statics Bold", (3, 1), 600, 540, 700, 1)]
    fn bag_of_statics_instance_builds_its_master(
        #[case] instance: &str,
        #[case] a_points_and_contours: (usize, i16),
        #[case] a_advance: u16,
        #[case] x_height: i16,
        #[case] weight_class: u16,
        #[case] a_glyph_class: u32,
    ) {
        let mut result = TestCompile::new_with_source_options(
            "glyphs3/BagOfStatics.glyphs",
            &SourceOptions {
                instance: Some(instance.to_string()),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        let font = result.font();
        assert!(font.fvar().is_err(), "{instance} must be static");
        let gid = result.get_gid("a");
        let glyphs = result.glyphs();
        let Some(glyf::Glyph::Simple(a)) = &glyphs.read()[gid.to_u32() as usize] else {
            panic!("'a' should be a simple glyph");
        };
        assert_eq!(
            (a.num_points(), a.number_of_contours()),
            a_points_and_contours
        );
        assert_eq!(font.hmtx().unwrap().advance(gid.into()), Some(a_advance));
        let os2 = font.os2().unwrap();
        assert_eq!(os2.sx_height(), Some(x_height));
        assert_eq!(os2.us_weight_class(), weight_class);
        let glyph_class = font
            .gdef()
            .ok()
            .and_then(|gdef| gdef.glyph_class_def())
            .map(|class_def| class_def.unwrap().get(gid))
            .unwrap_or_default();
        assert_eq!(glyph_class, a_glyph_class);
    }

    #[test]
    fn bag_of_statics_without_instance_is_unchanged() {
        // Without --instance the incompatible masters still fail as before.
        let mut result = TestCompile::new("glyphs3/BagOfStatics.glyphs", |options| options);
        let error = result.run_expect_err().to_string();
        assert!(error.contains("'a'"), "{error}");
    }

    #[rstest]
    // One source, and the instance doesn't sit on it: a single master is the
    // same everywhere, and the classes come from the instance's location
    #[case(
        "single_source_ranged.designspace",
        "Single Source Bold",
        "Bold",
        700,
        true
    )]
    // Selected by the name attribute
    #[case(
        "single_source_two_instances.designspace",
        "bold-instance",
        "Bold",
        700,
        true
    )]
    // The axis map covers only the source's location, as in SIL Alkalami and
    // Ramsina
    #[case(
        "single_source_partial_map.designspace",
        "Single Source Regular",
        "Regular",
        400,
        false
    )]
    // A sparse layer source is a master at another location; the instance on
    // the default one builds that master alone
    #[case(
        "single_source_sparse_layer.designspace",
        "Single Source Regular",
        "Regular",
        400,
        false
    )]
    // The instance on another source builds that source alone
    #[case("wght_var.designspace", "Wght Var Bold", "Bold", 700, true)]
    // A rule whose range doesn't cover the instance is dropped
    #[case(
        "single_source_rules.designspace",
        "Single Source Regular",
        "Regular",
        400,
        false
    )]
    fn designspace_instance_builds_static(
        #[case] source: &str,
        #[case] instance: &str,
        #[case] subfamily: &str,
        #[case] weight_class: u16,
        #[case] bold: bool,
    ) {
        let mut result = TestCompile::new_with_source_options(
            source,
            &SourceOptions {
                instance: Some(instance.to_string()),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        let font = result.font();
        assert!(font.fvar().is_err(), "static font expected");
        assert!(font.glyf().is_ok());
        assert!(
            font.gsub()
                .ok()
                .and_then(|gsub| gsub.feature_variations())
                .is_none(),
            "a static font has no feature variations"
        );
        let names = font.name().unwrap();
        assert_eq!(
            resolve_name(&names, NameId::SUBFAMILY_NAME).as_deref(),
            Some(subfamily)
        );
        let os2 = font.os2().unwrap();
        assert_eq!(os2.us_weight_class(), weight_class);
        assert_eq!(os2.us_width_class(), 5);
        assert_eq!(os2.fs_selection().contains(SelectionFlags::BOLD), bold);
    }

    #[rstest]
    // The lone source isn't at the declared default: no default master, as
    // without --instance
    #[case(
        "single_source_off_default.designspace",
        "Single Source Bold",
        "no source at the default location"
    )]
    // A rule covering the instance would swap glyphs, which fontc doesn't do yet
    #[case(
        "single_source_rules.designspace",
        "Single Source Bold",
        "doesn't apply rules"
    )]
    fn designspace_instance_errors(
        #[case] source: &str,
        #[case] instance: &str,
        #[case] message: &str,
    ) {
        let input = Input::new(&testdata_dir().join(source)).unwrap();
        let error = input
            .create_source(&SourceOptions {
                instance: Some(instance.to_string()),
                ..Default::default()
            })
            .err()
            .expect("must not build")
            .to_string();
        assert!(error.contains(message), "{error}");
    }

    #[test]
    fn input_lists_instances() {
        let input = Input::new(&testdata_dir().join("wght_var.designspace")).unwrap();
        assert_eq!(
            input.instances().unwrap(),
            ["Wght Var Regular", "Wght Var Bold"]
        );
    }

    #[test]
    fn designspace_instance_on_another_source_has_the_default_glyph_set() {
        // WghtVar-Bold.ufo has a glyph, bonus_bar, that the default source
        // doesn't: like fontmake -i, the font has the default source's glyphs
        let mut result = TestCompile::new_with_source_options(
            "wght_var.designspace",
            &SourceOptions {
                instance: Some("Wght Var Bold".to_string()),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        let glyph_order = result.fe_context.glyph_order.get();
        // in the default source's order: its public.glyphOrder lists only plus,
        // so bar comes after it. WghtVar-Bold.ufo has no lib, so taking the
        // order from the instance's source would give .notdef, bar, plus
        let order: Vec<_> = glyph_order.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(order, [".notdef", "plus", "bar"]);
    }

    #[rstest]
    // Instance at wght 100, wdth 100, the only master at 90, 120; the
    // instance's weight class 700 and width class 3 apply
    #[case("static_export_off_master.glyphs", 700, 3)]
    // Master Axis Location at Weight 300, instance weight class 800: the
    // instance's class applies (fontmake gives 300, from the location)
    #[case("static_export_axis_location.glyphs", 800, 5)]
    // Only a Width axis: the instance's weight class 700 still applies
    // (glyphsLib drops it)
    #[case("static_export_width_axis_only.glyphs", 700, 5)]
    // Only a Weight axis: the instance's width class 3 still applies
    #[case("static_export_weight_axis_only.glyphs", 400, 3)]
    fn static_export_classes_are_the_instance_classes(
        #[case] source: &str,
        #[case] weight: u16,
        #[case] width: u16,
    ) {
        // Expected values are Glyphs.app 3.5 exports: the instance's own
        // weight and width classes, whatever its location, the axes and their
        // mappings.
        let result = TestCompile::compile_source(source);
        let font = result.font();
        let os2 = font.os2().unwrap();
        assert_eq!(
            (os2.us_weight_class(), os2.us_width_class()),
            (weight, width)
        );
        assert!(font.fvar().is_err());
    }

    #[test]
    fn populates_unicode_range() {
        let result = TestCompile::compile_source("static.designspace");
        let font = result.font();
        let os2 = font.os2().unwrap();

        assert_eq!(
            (1, 1 << 6, 0, 0),
            (
                os2.ul_unicode_range_1(),
                os2.ul_unicode_range_2(),
                os2.ul_unicode_range_3(),
                os2.ul_unicode_range_4()
            ),
            "Should set bit 1, Latin-1 Supplement and bit 38, Math Operators",
        );
    }

    #[test]
    fn prefers_explicit_os_x_class() {
        let result = TestCompile::compile_source("fontinfo.designspace");
        let font = result.font();
        let os2 = font.os2().unwrap();

        assert_eq!((800, 8), (os2.us_weight_class(), os2.us_width_class(),),);
    }

    #[test]
    fn os2_superscript_reuses_explicit_subscript() {
        // if a font has explicitly stated a value for the subscriptXSize and related
        // metrics, but not the superscript equivalents, we should reuse the
        // subscript values.

        let result = TestCompile::compile_source("glyphs2/SuperscriptCustomParamFallback.glyphs");
        let font = result.font();
        let os2 = font.os2().unwrap();
        assert_eq!(os2.y_superscript_x_size(), 701);
        assert_eq!(os2.y_superscript_y_size(), 659);
        assert_eq!(os2.y_superscript_y_offset(), 350); // default: ppem * 0.35
    }

    #[test]
    fn glyphs_app_ir_categories() {
        let result = TestCompile::compile_source("glyphs3/Oswald-glyph-categories.glyphs");
        let categories = &result.fe_context.gdef_categories.get().categories;
        assert_eq!(categories.get("a"), Some(&GlyphClassDef::Base));
        assert_eq!(categories.get("acutecomb"), Some(&GlyphClassDef::Mark));
        assert_eq!(categories.get("brevecomb"), Some(&GlyphClassDef::Mark));
        assert_eq!(
            categories.get("brevecomb_acutecomb"),
            Some(&GlyphClassDef::Mark)
        );
        assert_eq!(categories.get("f_a"), Some(&GlyphClassDef::Ligature));
        assert_eq!(categories.get(".notdef"), None);
        // U1C82 has no source category but gets Base from propagated anchors
        // (see also: glyphs2fontir category_can_be_none test for preliminary category)
        assert_eq!(categories.get("U1C82"), Some(&GlyphClassDef::Base));
    }

    // A "Mark, Spacing" glyph (tilde, U+02DC) composed of a "Mark, Nonspacing" component
    // (tildecomb) should not be classified as GDEF Base. Without the fix, anchor propagation
    // copied tildecomb's `top` anchor into tilde, causing recompute_gdef_categories to infer
    // it as Base. With the fix, any Mark-category glyph that already has anchors skips
    // component propagation (matching glyphsLib), leaving tilde unclassified.
    #[test]
    fn mark_spacing_glyph_not_classified_as_base() {
        let result = TestCompile::compile_source("glyphs3/MarkSpacingGdef.glyphs");
        let categories = &result.fe_context.gdef_categories.get().categories;
        assert_eq!(categories.get("tildecomb"), Some(&GlyphClassDef::Mark));
        assert_eq!(categories.get("tilde"), None);
    }

    #[test]
    fn glyphs_app_bracket_glyph_categories() {
        let result = TestCompile::compile_source("glyphs3/PropagateAnchorsTest.glyphs");
        let categories = &result.fe_context.gdef_categories.get().categories;
        assert_eq!(
            categories.get("A.BRACKET.varAlt01"),
            Some(&GlyphClassDef::Base)
        );
        assert_eq!(
            categories.get("Aacute.BRACKET.varAlt01"),
            Some(&GlyphClassDef::Base)
        );
        assert_eq!(categories.get(".notdef"), None);
    }

    // The glyphs split from color layers keep the parent's attaching anchors but
    // glyphsLib never classifies them: it builds public.openTypeCategories before
    // creating them. https://github.com/googlefonts/fontc/issues/1870
    #[test]
    fn color_layer_glyphs_get_no_gdef_class() {
        for source in [
            "glyphs3/COLRv0-2layers.glyphs",
            "glyphs3/COLRv1-manyshapes-per-glyph.glyphs",
        ] {
            let result = TestCompile::compile_source(source);
            let categories = &result.fe_context.gdef_categories.get().categories;
            assert_eq!(categories.get("A"), Some(&GlyphClassDef::Base), "{source}");
            assert_eq!(categories.get("A.color0"), None, "{source}");
            assert_eq!(categories.get("A.color1"), None, "{source}");
        }

        let result = TestCompile::compile_source("glyphs3/COLRv0-marks.glyphs");
        let categories = &result.fe_context.gdef_categories.get().categories;
        for mark in ["circumflexcomb", "mymark", "mymark2"] {
            assert_eq!(categories.get(mark), Some(&GlyphClassDef::Mark), "{mark}");
            assert_eq!(categories.get(format!("{mark}.color0").as_str()), None);
        }
    }

    // Glyphs decomposes a static TrueType instance's transformed components,
    // unless 'Keep Transformed Components' says not to, and the glyphs
    // 'Decompose Glyphs' names. A flipped component kept as one cuts a hole
    // where it overlaps another (FG-395).
    #[rstest]
    #[case::glyphs_default("Regular", false, true)]
    #[case::kept("Kept", true, false)]
    fn glyphs_static_instance_decomposes_like_glyphs(
        #[case] instance: &str,
        #[case] arrow_kept: bool,
        #[case] bars_decomposed: bool,
    ) {
        let mut result = TestCompile::new_with_source_options(
            "glyphs3/DecomposeInstanceComponents.glyphs",
            &SourceOptions {
                instance: Some(format!("Test {instance}")),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        let composite = |name: &str| matches!(result.read_be_glyph(name), RawGlyph::Composite(_));
        assert_eq!(composite("arrowupdn"), arrow_kept, "arrowupdn");
        assert_eq!(composite("twobars"), !bars_decomposed, "twobars");
        if !arrow_kept {
            // Both arrows (100000 units each) run the same way, so the
            // 62500 where they overlap stays ink: 137500. Kept reversed,
            // the overlap would cancel, leaving 75000.
            let glyph = result.read_ir_glyph("arrowupdn");
            let ink: f64 = glyph
                .default_instance()
                .contours
                .iter()
                .map(kurbo::Shape::area)
                .sum();
            assert_eq!(ink.abs(), 137500.0);
        }
    }

    /// One glyph of a static TrueType export: advance, bounds, composite.
    type ExportedGlyph = (u16, [i32; 4], bool);

    /// Glyphs' own TrueType export of an instance of glyphs3/FG396Oracle.glyphs
    /// (`version` "g35" or "g41"), by glyph name in the font.
    fn glyphs_app_export(version: &str, instance: &str) -> BTreeMap<String, ExportedGlyph> {
        let path = testdata_dir().join("glyphs3/FG396Oracle-glyphs-exports.txt");
        let text = fs::read_to_string(path).unwrap();
        let header = format!("== FG396Oracle-{instance}.{version}.ttf");
        let mut lines = text.lines().skip_while(|line| *line != header).skip(1);
        let mut glyphs = BTreeMap::new();
        for line in lines.by_ref().take_while(|line| line.starts_with("  ")) {
            // `  name  adv 600 bounds [100, 0, 500, 700] outline c1`
            let (name, rest) = line.trim().split_once(' ').unwrap();
            let advance = rest.split_whitespace().nth(1).unwrap().parse().unwrap();
            let bounds = &rest[rest.find('[').unwrap() + 1..rest.find(']').unwrap()];
            let bounds: Vec<i32> = bounds.split(", ").map(|v| v.parse().unwrap()).collect();
            let composite = rest.contains(" composite ");
            glyphs.insert(
                name.to_string(),
                (advance, bounds.try_into().unwrap(), composite),
            );
        }
        assert!(!glyphs.is_empty(), "no {header}");
        glyphs
    }

    // Each instance of a synthetic source built as Glyphs builds it, checked
    // against Glyphs 3.5's own TrueType export of it, glyph by glyph: the
    // components Glyphs aligns again, the drawing a renamed component shows,
    // and what a static TrueType decomposes. Where Glyphs 3.5 and 4.1
    // disagree the test says which one fontc follows.
    #[rstest]
    #[case("Regular")]
    #[case("Renamed")]
    #[case("RenamedSS")]
    #[case("RenamedRemoved")]
    #[case("Kept")]
    fn glyphs_static_instance_builds_what_glyphs_exports(#[case] instance: &str) {
        let mut result = TestCompile::new_with_source_options(
            "glyphs3/FG396Oracle.glyphs",
            &SourceOptions {
                instance: Some(format!("FG396Oracle {instance}")),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        let font = result.font();
        let post = font.post().unwrap();
        let glyf = font.glyf().unwrap();
        let loca = font.loca(None).unwrap();
        let hmtx = font.hmtx().unwrap();
        let mut ours = BTreeMap::new();
        for gid in 0..font.maxp().unwrap().num_glyphs() {
            let gid = GlyphId16::new(gid);
            let name = post.glyph_name(gid).unwrap().to_string();
            if name == ".notdef" || name == "space" {
                continue;
            }
            let glyph = loca.get_glyf(gid.into(), &glyf).unwrap().unwrap();
            let bounds =
                [glyph.x_min(), glyph.y_min(), glyph.x_max(), glyph.y_max()].map(i32::from);
            let composite = matches!(glyph, write_fonts::read::tables::glyf::Glyph::Composite(_));
            ours.insert(name, (hmtx.advance(gid.into()).unwrap(), bounds, composite));
        }
        let g35 = glyphs_app_export("g35", instance);
        let g41 = glyphs_app_export("g41", instance);
        assert_eq!(
            ours.keys().collect::<Vec<_>>(),
            g35.keys().collect::<Vec<_>>(),
            "the glyphs"
        );
        for (name, &(advance, bounds, composite)) in &g35 {
            let mut expected = (advance, bounds, composite);
            // Glyphs 3.5 puts a turned copy of a glyph it doesn't align
            // 800 units low, its own `pos` y lost; 4.1 and fontc keep it
            if name.starts_with("pipeR.case.") {
                expected.1 = g41[name].1;
            }
            // Glyphs decomposes a glyph made of the same component twice, the
            // copies overlapping, even with Keep Transformed Components; fontc
            // keeps a composite unless a component is transformed. The
            // outlines are the same.
            if name == "uni21C8" || (instance == "Kept" && name == "arrowupdn") {
                expected.2 = ours[name].2;
            }
            assert_eq!(ours[name], expected, "{instance}: {name}");
        }
        // Glyphs 4.1 gives an aligned `.case` glyph that a rename made zero
        // advance, its drawing moved half its width left; fontc follows 3.5
        if instance == "Renamed" {
            assert_eq!(g41["pipe.case"].0, 0);
            assert_eq!(ours["pipe.case"].0, 600);
        }
    }

    fn compile_color_instance(instance: &str, flavor_otf: bool) -> TestCompile {
        let mut result = TestCompile::new_with_source_options(
            "glyphs3/ColorExportParameters.glyphs",
            &SourceOptions {
                instance: Some(format!("Test {instance}")),
                ..Default::default()
            },
            |mut options| {
                if flavor_otf {
                    options.flags.set(Flags::CFF_OUTLINES, true);
                    options.flags.set(Flags::DECOMPOSE_COMPONENTS, true);
                }
                options
            },
        );
        result.run();
        result
    }

    /// Each glyph's SVG document, by name.
    fn svg_documents(result: &TestCompile) -> BTreeMap<String, String> {
        let font = result.font();
        let svg = font.svg().unwrap();
        result
            .fe_context
            .glyph_order
            .get()
            .iter()
            .filter_map(|(gid, name)| {
                svg.glyph_data(gid.into())
                    .map(|data| (name.to_string(), String::from_utf8(data.to_vec()).unwrap()))
            })
            .collect()
    }

    fn fills(document: &str) -> Vec<&str> {
        document
            .split("<path ")
            .skip(1)
            .map(|path| path.split(" d=").next().unwrap())
            .collect()
    }

    // An instance that turns COLR off and SVG on gets an SVG table as Glyphs
    // exports it, and neither COLR nor CPAL nor the palette layers' glyphs.
    #[rstest]
    #[case::ttf(false)]
    #[case::otf(true)]
    fn an_instance_can_draw_its_color_layers_in_an_svg_table(#[case] otf: bool) {
        let result = compile_color_instance("Svg", otf);
        let font = result.font();
        for tag in [b"COLR", b"CPAL"] {
            assert!(font.table_data(Tag::new(tag)).is_none(), "{tag:?}");
        }
        assert!(!result.contains_glyph("A.color0"));
        assert!(!result.contains_glyph("A.color1"));
        let documents = svg_documents(&result);
        assert_eq!(
            documents.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["A", "Adot", "dot"],
            "a glyph whose name starts with _ has no document"
        );
        let gid = result.get_gid("A").to_u32();
        assert!(
            documents["A"].starts_with(&format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" id="glyph{gid}"><path "#
            )),
            "{}",
            documents["A"]
        );
        let blue = r##"fill="#0000FF" fill-opacity="0.5019607843137255""##;
        assert_eq!(fills(&documents["A"]), vec![blue, r#"fill="currentColor""#]);
        // a composite draws its color component's layers and its other
        // components in the text color
        assert_eq!(
            fills(&documents["Adot"]),
            vec![blue, r#"fill="currentColor""#, r#"fill="currentColor""#]
        );
        assert_eq!(fills(&documents["dot"]), vec![r#"fill="currentColor""#]);
        // y points down; dot's square moved 10 right, as the component says
        assert!(
            documents["Adot"].contains("260,-500"),
            "{}",
            documents["Adot"]
        );
    }

    #[test]
    fn an_instance_can_turn_color_off() {
        let result = compile_color_instance("Plain", true);
        let font = result.font();
        for tag in [b"COLR", b"CPAL", b"SVG "] {
            assert!(font.table_data(Tag::new(tag)).is_none(), "{tag:?}");
        }
        assert!(!result.contains_glyph("A.color0"));
    }

    #[test]
    fn an_instance_without_color_parameters_has_colr() {
        let result = compile_color_instance("Colr", false);
        let font = result.font();
        assert!(font.table_data(Tag::new(b"COLR")).is_some());
        assert!(font.table_data(Tag::new(b"CPAL")).is_some());
        assert!(font.table_data(Tag::new(b"SVG ")).is_none());
        assert!(result.contains_glyph("A.color0"));
    }

    // Glyphs.app zeroes the advance of a nonspacing mark's color layer glyphs
    #[test]
    fn colr0_mark_layer_glyphs_have_zero_advance() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-marks.glyphs");
        let width = |name: &str| {
            result
                .fe_context
                .glyphs
                .get(&FeWorkIdentifier::Glyph(name.into()))
                .default_instance()
                .width
        };
        for (name, expected) in [
            ("circumflexcomb", 0.0),
            ("circumflexcomb.color0", 0.0),
            ("mymark", 0.0),
            ("mymark.color0", 0.0),
            ("mymark2", 0.0),
            ("mymark2.color0", 0.0),
        ] {
            assert_eq!(width(name), expected, "{name}");
        }
    }

    /// Build mapping from glyphs-reader master id to normalized location.
    fn build_master_id_to_location<'a>(
        expected: &'a glyphs_reader::Font,
        static_metadata: &ir::StaticMetadata,
    ) -> std::collections::HashMap<&'a str, NormalizedLocation> {
        use fontdrasil::coords::{DesignCoord, DesignLocation};

        expected
            .masters
            .iter()
            .map(|master| {
                let design_loc: DesignLocation = expected
                    .axes
                    .iter()
                    .zip(&master.axes_values)
                    .map(|(axis, &value)| {
                        let tag: fontdrasil::types::Tag = axis.tag.parse().expect("valid tag");
                        (tag, DesignCoord::new(value.into_inner()))
                    })
                    .collect();
                let normalized = design_loc
                    .to_normalized(&static_metadata.all_source_axes)
                    .expect("test coordinates should be valid");
                (master.id.as_str(), normalized)
            })
            .collect()
    }

    /// Helper to compare IR anchors against expected glyphs-reader anchors at a specific location.
    fn assert_anchors_match(
        our_anchors: &ir::GlyphAnchors,
        expected_anchors: &[glyphs_reader::Anchor],
        glyph_name: &str,
        location: &NormalizedLocation,
    ) {
        assert_eq!(
            our_anchors.anchors.len(),
            expected_anchors.len(),
            "Anchor count mismatch for glyph '{glyph_name}'"
        );

        for (our_anchor, expected_anchor) in our_anchors.anchors.iter().zip(expected_anchors) {
            assert_eq!(
                our_anchor.kind.to_name(),
                expected_anchor.name,
                "Anchor name mismatch for glyph '{glyph_name}'"
            );
            assert_eq!(
                our_anchor.positions.get(location),
                Some(&expected_anchor.pos),
                "Anchor '{}' position mismatch for glyph '{glyph_name}'",
                expected_anchor.name
            );
        }
    }

    /// Verify anchor propagation produces correct positions.
    ///
    /// Loads PropagateAnchorsTest-propagated.glyphs (produced by Glyphs.app) as reference
    /// and compares our propagated anchor positions against it at all master locations.
    #[test]
    fn propagate_anchors_real_files() {
        use glyphs_reader::Font;

        let result = TestCompile::compile_source("glyphs3/PropagateAnchorsTest.glyphs");

        // Load the reference file with expected anchor values from Glyphs.app
        let expected = Font::load(
            &crate::testdata_dir().join("glyphs3/PropagateAnchorsTest-propagated.glyphs"),
        )
        .expect("Failed to load reference file");

        let static_metadata = result.fe_context.static_metadata.get();
        let master_id_to_location = build_master_id_to_location(&expected, &static_metadata);

        // Compare anchors for all composite glyphs at all master locations
        for (glyph_name, expected_glyph) in &expected.glyphs {
            // Skip glyphs without components (simple glyphs don't get propagated anchors)
            if !expected_glyph.has_components() {
                continue;
            }

            // Does this glyph have anchors in at least one master layer?
            // (Bracket layers are excluded - they become separate IR glyphs)
            let has_expected_anchors = expected_glyph.layers.iter().any(|l| {
                master_id_to_location.contains_key(l.layer_id.as_str()) && !l.anchors.is_empty()
            });

            // Get our propagated anchors
            let our_anchors = result
                .fe_context
                .anchors
                .try_get(&FeWorkIdentifier::Anchor(glyph_name.as_str().into()));

            if has_expected_anchors && our_anchors.is_none() {
                panic!(
                    "Missing anchors for composite '{glyph_name}' which has expected anchors in reference"
                );
            }

            let Some(our_anchors) = our_anchors else {
                continue; // Composite with no expected anchors (components have none)
            };

            // Check each layer (master)
            for expected_layer in &expected_glyph.layers {
                if expected_layer.anchors.is_empty() {
                    continue;
                }

                let Some(location) = master_id_to_location.get(expected_layer.layer_id.as_str())
                else {
                    continue; // Skip non-master layers (e.g., bracket layers)
                };

                assert_anchors_match(&our_anchors, &expected_layer.anchors, glyph_name, location);
            }
        }
    }

    /// Verify anchor propagation can be disabled via custom parameter.
    #[test]
    fn dont_propagate_anchors() {
        let result = TestCompile::compile_source("glyphs2/DontPropagateAnchors.glyphs");

        // The source has propagateAnchors = false, so Aacute (a composite) should have no anchors
        let anchors = result
            .fe_context
            .anchors
            .try_get(&FeWorkIdentifier::Anchor("Aacute".into()));
        assert!(
            anchors.is_none() || anchors.unwrap().anchors.is_empty(),
            "Aacute should have no anchors when propagateAnchors is disabled"
        );

        // Also verify the flag is not set
        assert!(
            !result.fe_context.flags.contains(Flags::PROPAGATE_ANCHORS),
            "PROPAGATE_ANCHORS flag should not be set"
        );
    }

    #[test]
    fn propagate_anchors_with_unrelated_ufo2ft_filter() {
        let result =
            TestCompile::compile_source("glyphs3/UfoFiltersWithoutPropagateAnchors.glyphs");
        let anchors = result
            .fe_context
            .anchors
            .get(&FeWorkIdentifier::Anchor("Aacute".into()));
        let names = anchors
            .anchors
            .iter()
            .map(|anchor| anchor.original_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["top"]);
    }

    #[test]
    fn propagate_anchors_filter_loses_to_custom_parameter() {
        let result = TestCompile::compile_source("glyphs3/UfoFiltersDontPropagateAnchors.glyphs");
        let anchors = result
            .fe_context
            .anchors
            .try_get(&FeWorkIdentifier::Anchor("Aacute".into()));
        assert!(anchors.is_none() || anchors.unwrap().anchors.is_empty());
    }

    /// Verify anchors propagate through a single-layer smart component.
    ///
    /// Regression test for <https://github.com/googlefonts/fontc/issues/1973>.
    /// When a smart component has only one layer per master, we preserve
    /// the component reference and return no anchors from instantiation.
    /// Anchors must still reach the outermost composite via propagation
    /// through the component chain: composite → flipped(smart) → base.
    #[test]
    fn propagate_anchors_through_single_layer_smart_component() {
        let result = TestCompile::compile_source("glyphs3/SmartComponentSingleLayerAnchors.glyphs");

        let anchors = result
            .fe_context
            .anchors
            .try_get(&FeWorkIdentifier::Anchor("composite".into()))
            .expect("composite should have propagated anchors");

        // base "top" at (200, 400), propagated through:
        //   flipped [-1, 0, 0, -1, 417, 353] → (217, -47)
        //   composite translate(0, 376)       → (217, 329)
        // The 180° rotation renames "top" → "bottom" (see rename_anchor_for_scale).
        let bottom = anchors
            .anchors
            .iter()
            .find(|a| a.original_name == "bottom")
            .unwrap_or_else(|| {
                let names: Vec<_> = anchors.anchors.iter().map(|a| &a.original_name).collect();
                panic!("composite should have a 'bottom' anchor (renamed from base's 'top'), found: {names:?}")
            });
        let pos = bottom.default_pos();
        assert_eq!(
            (pos.x as i32, pos.y as i32),
            (217, 329),
            "anchor should be transformed through the full component chain"
        );
    }

    /// Verify anchor propagation works correctly for bracket layers.
    ///
    /// Bracket layers become separate glyphs in IR (e.g., A.BRACKET.varAlt01).
    /// These should also get propagated anchors at all master locations.
    #[test]
    fn propagate_anchors_bracket_layers() {
        use glyphs_reader::Font;

        let result = TestCompile::compile_source("glyphs3/PropagateAnchorsTest.glyphs");

        // Load the reference file
        let expected = Font::load(
            &crate::testdata_dir().join("glyphs3/PropagateAnchorsTest-propagated.glyphs"),
        )
        .expect("Failed to load reference file");

        let static_metadata = result.fe_context.static_metadata.get();
        let master_id_to_location = build_master_id_to_location(&expected, &static_metadata);

        // Check Aacute's bracket layers specifically
        // In the source, Aacute has bracket layers with axisRules min=500
        // These become separate glyphs in IR: Aacute.BRACKET.varAlt01
        let expected_glyph = expected.glyphs.get("Aacute").expect("Aacute should exist");
        assert_eq!(
            expected_glyph.bracket_layers.len(),
            2,
            "Aacute should have 2 bracket layers (one per master)"
        );

        let our_anchors = result
            .fe_context
            .anchors
            .try_get(&FeWorkIdentifier::Anchor("Aacute.BRACKET.varAlt01".into()))
            .expect("Aacute.BRACKET.varAlt01 should have anchors");

        // Check each bracket layer at its corresponding master location
        for bracket_layer in &expected_glyph.bracket_layers {
            let master_id = bracket_layer
                .associated_master_id
                .as_deref()
                .expect("bracket layer should have associated master");
            let location = master_id_to_location
                .get(master_id)
                .expect("master id should map to a location");

            assert_anchors_match(
                &our_anchors,
                &bracket_layer.anchors,
                "Aacute.BRACKET.varAlt01",
                location,
            );
        }
    }

    // Tests AlumniSans-wononly.glyphs where only bracket layers have components.
    ///
    /// "won" regular layers are simple outlines (no components), but bracket layers
    /// are composites referencing W. This verifies that "won.BRACKET.varAlt01" gets
    /// its anchors propagated from the W component.
    #[test]
    fn propagate_anchors_bracket_only_components() {
        let result = TestCompile::compile_source("glyphs2/AlumniSans-wononly.glyphs");
        let static_metadata = result.fe_context.static_metadata.get();

        let anchors = result
            .fe_context
            .anchors
            .try_get(&FeWorkIdentifier::Anchor("won.BRACKET.varAlt01".into()))
            .expect("won.BRACKET.varAlt01 should have anchors");

        assert_eq!(
            anchors.anchors.len(),
            2,
            "won.BRACKET.varAlt01 should have exactly 2 anchors"
        );
        for anchor in &anchors.anchors {
            assert_eq!(
                anchor.positions.len(),
                static_metadata.variation_model.locations().count(),
                "anchor '{}' should have position at each master",
                anchor.kind.to_name()
            );
        }
    }

    #[test]
    fn ufo_app_ir_categories_matches_glyphs() {
        let glyphs = TestCompile::compile_source("glyphs3/Oswald-glyph-categories.glyphs");
        let ufo = TestCompile::compile_source("Oswald-glyph-categories/Oswald-Regular.designspace");

        assert_eq!(
            glyphs.fe_context.gdef_categories.get().categories,
            ufo.fe_context.gdef_categories.get().categories
        )
    }

    #[test]
    fn captures_vendor_id() {
        let result = TestCompile::compile_source("glyphs3/TheBestNames.glyphs");
        let font = result.font();

        let os2 = font.os2().unwrap();
        assert_eq!(Tag::new(b"RODS"), os2.ach_vend_id());
    }

    fn assert_maxp_composite(
        src: &str,
        max_component_depth: u16,
        max_composite_points: u16,
        max_composite_contours: u16,
    ) {
        let result = TestCompile::compile_source(src);
        let font = result.font();
        let maxp = font.maxp().unwrap();

        assert_eq!(
            (
                max_component_depth,
                max_composite_points,
                max_composite_contours
            ),
            (
                maxp.max_component_depth().unwrap(),
                maxp.max_composite_points().unwrap(),
                maxp.max_composite_contours().unwrap()
            )
        );
    }

    #[test]
    fn maxp_with_no_components() {
        assert_maxp_composite("glyphs3/StaticBoldItalic.glyphs", 0, 0, 0);
    }

    #[test]
    fn maxp_with_shallow_components() {
        assert_maxp_composite("glyphs2/Component.glyphs", 1, 8, 2);
    }

    #[test]
    fn maxp_with_deep_components() {
        assert_maxp_composite("glyphs3/NestedComponent.glyphs", 3, 12, 3);
    }

    fn assert_created_set(source: &str) {
        let result = TestCompile::compile_source(source);
        let font = result.font();
        let head = font.head().unwrap();

        // TIL Mac has an epoch of it's own
        let mac_epoch = Utc.with_ymd_and_hms(1904, 1, 1, 0, 0, 0).unwrap();
        let created = mac_epoch
            .checked_add_signed(Duration::try_seconds(head.created().as_secs()).unwrap())
            .unwrap();

        // We should match 2023-05-05 15:11:55 +0000
        assert_eq!(
            Utc.with_ymd_and_hms(2023, 5, 5, 15, 11, 55).unwrap(),
            created
        );
    }

    #[test]
    fn captures_created_from_glyphs() {
        assert_created_set("glyphs3/Dated.glyphs");
    }

    #[test]
    fn captures_created_from_designspace() {
        assert_created_set("wght_var.designspace");
    }

    #[test]
    fn generates_stat() {
        let result = TestCompile::compile_source("wght_var.designspace");
        let font = result.font();

        let name = font.name().unwrap();
        let stat = font.stat().unwrap();
        assert_eq!(
            ("Regular", vec![Tag::new(b"wght"),]),
            (
                resolve_name(&name, stat.elided_fallback_name_id().unwrap())
                    .unwrap()
                    .as_str(),
                stat.design_axes()
                    .unwrap()
                    .iter()
                    .map(|ar| ar.axis_tag())
                    .collect::<Vec<_>>(),
            )
        );
    }

    #[test]
    fn generates_glyphs_stat_labels() {
        use write_fonts::read::tables::stat::AxisValue;

        // Regular and Bold instances with a Variable Font Setting; the Black
        // instance at 900 lies outside the wght axis and gets no value
        let result = TestCompile::compile_source("glyphs3/StatLabels.glyphs");
        let font = result.font();
        let name = font.name().unwrap();
        let stat = font.stat().unwrap();

        assert_eq!(
            stat.design_axes()
                .unwrap()
                .iter()
                .map(|axis| axis.axis_tag())
                .collect::<Vec<_>>(),
            [Tag::new(b"wght"), Tag::new(b"ital")]
        );
        assert_eq!(
            resolve_name(&name, stat.elided_fallback_name_id().unwrap()).unwrap(),
            "Regular"
        );

        let values = stat.offset_to_axis_values().unwrap().unwrap();
        assert_eq!(values.axis_values().len(), 3);

        let AxisValue::Format3(regular) = values.axis_values().get(0).unwrap() else {
            panic!("expected style-linked Regular weight");
        };
        assert_eq!(regular.axis_index(), 0);
        assert_eq!(
            resolve_name(&name, regular.value_name_id()).unwrap(),
            "Regular"
        );
        assert_eq!(regular.value().to_f64(), 400.0);
        assert_eq!(regular.linked_value().to_f64(), 700.0);

        let AxisValue::Format1(bold) = values.axis_values().get(1).unwrap() else {
            panic!("expected unlinked Bold weight");
        };
        assert_eq!(bold.axis_index(), 0);
        assert_eq!(resolve_name(&name, bold.value_name_id()).unwrap(), "Bold");
        assert_eq!(bold.value().to_f64(), 700.0);

        let AxisValue::Format3(roman) = values.axis_values().get(2).unwrap() else {
            panic!("expected style-linked synthetic Roman value");
        };
        assert_eq!(roman.axis_index(), 1);
        assert_eq!(resolve_name(&name, roman.value_name_id()).unwrap(), "Roman");
        assert_eq!(roman.value().to_f64(), 0.0);
        assert_eq!(roman.linked_value().to_f64(), 1.0);
    }

    fn assert_simple_kerning(source: &str) {
        let result = TestCompile::compile_source(source);

        let kerning_locations = result.fe_context.kerning_locations.get();

        let expected_groups = vec![
            (
                KernGroup::Side1("bracketleft_R".into()),
                vec!["bracketleft"],
            ),
            (
                KernGroup::Side1("bracketright_R".into()),
                vec!["bracketright"],
            ),
            (
                KernGroup::Side2("bracketleft_L".into()),
                vec!["bracketleft"],
            ),
            (
                KernGroup::Side2("bracketright_L".into()),
                vec!["bracketright"],
            ),
        ];

        let wght = Tag::new(b"wght");
        let mut kerns: HashMap<KernPair, Vec<(String, f64)>> = HashMap::new();
        for kern_loc in kerning_locations.locations.iter() {
            assert_eq!(
                vec![wght],
                kern_loc.axis_tags().cloned().collect::<Vec<_>>()
            );

            let kerns_at = result
                .fe_context
                .kerning_at
                .get(&FeWorkIdentifier::KernInstance(kern_loc.clone()));

            // groups are per-source; in these fixtures every master declares
            // the same ones
            let mut groups: Vec<_> = kerns_at
                .groups
                .iter()
                .map(|(name, entries)| {
                    let mut entries: Vec<_> = entries.iter().map(|e| e.as_str()).collect();
                    entries.sort();
                    (name.to_owned(), entries)
                })
                .collect();
            groups.sort();
            assert_eq!(groups, expected_groups, "groups at {kern_loc:?}");

            for (pair, adjustment) in kerns_at.kerns.iter() {
                kerns.entry(pair.clone()).or_default().push((
                    format!(
                        "wght {}",
                        kern_loc.iter().map(|(_, v)| *v).next().unwrap().to_f64()
                    ),
                    adjustment.0,
                ));
            }
        }
        let mut kerns: Vec<_> = kerns
            .into_iter()
            .map(|((left, right), mut values)| {
                values.sort_by_key(|(s, _)| s.clone());
                (left, right, values)
            })
            .collect();
        kerns.sort_by_key(|(left, right, _)| (left.clone(), right.clone()));

        assert_eq!(
            kerns,
            vec![
                (
                    KernSide::Glyph("bracketleft".into()),
                    KernSide::Glyph("bracketright".into()),
                    vec![
                        ("wght 0".to_string(), -300.0),
                        ("wght 1".to_string(), -150.0)
                    ],
                ),
                (
                    KernSide::Glyph("exclam".into()),
                    KernSide::Glyph("exclam".into()),
                    vec![
                        ("wght 0".to_string(), -360.0),
                        ("wght 1".to_string(), -100.0)
                    ],
                ),
                (
                    KernSide::Glyph("exclam".into()),
                    KernSide::Glyph("hyphen".into()),
                    vec![("wght 0".to_string(), 20.0),],
                ),
                (
                    KernSide::Glyph("exclam".into()),
                    KernSide::Group(KernGroup::Side2("bracketright_L".into())),
                    vec![("wght 0".to_string(), -160.0),],
                ),
                (
                    KernSide::Glyph("hyphen".into()),
                    KernSide::Glyph("hyphen".into()),
                    vec![
                        ("wght 0".to_string(), -150.0),
                        ("wght 1".to_string(), -50.0)
                    ],
                ),
                (
                    KernSide::Group(KernGroup::Side1("bracketleft_R".into())),
                    KernSide::Glyph("exclam".into()),
                    vec![("wght 0".to_string(), -165.0),],
                ),
            ],
        );
    }

    #[test]
    fn kerning_from_glyphs() {
        assert_simple_kerning("glyphs3/WghtVar.glyphs");
    }

    #[test]
    fn kerning_from_ufo() {
        assert_simple_kerning("designspace_from_glyphs/WghtVar.designspace");
    }

    // A glyph-to-class kern exception present in only some masters used to get
    // backfilled, at the masters that omit it, with the class-to-class value.
    // Because glyph-to-class outranks class-to-glyph, that backfill then shadows
    // a competing class-to-glyph exception on the cells they share, producing --
    // at those locations -- a value the source never resolves to for the cell
    // (a "phantom"). We resolve such exceptions at the cell level instead,
    // splitting out only the glyphs whose value diverges. This mirrors the
    // equivalent fix in ufo2ft's kernFeatureWriter.
    // See https://github.com/googlefonts/fontc/issues/2035.
    #[test]
    fn partial_master_kern_exception_is_resolved_per_cell() {
        let result = TestCompile::compile_source("PartialKernException.designspace");

        // pairs untouched by the cell-level resolution must come through
        // unchanged.
        assert_eq!(
            dump_kern_adjustments(&result),
            vec![
                // Greek: the exception (iotadasiaoxia, @GRK_iotaLeft)=30 is present
                // only in the default master and its cells diverge, so the
                // glyph-to-class pair is gone, replaced by per-member glyph-glyph
                // pairs carrying the cell-faithful values: iotadasiaoxia falls
                // through to the class-to-class value at wght 1 (50),
                // iotapsilioxia to the class-to-glyph exception (30).
                "iotadasiaoxia iotadasiaoxia: [30, 50]",
                "iotadasiaoxia iotapsilioxia: [30, 30]",
                // Ethiopic: the mirror case -- the exception
                // (qhwee-ethiopic, @ethi_ca)=30 is present only in the *other*
                // master, so the phantom would land on the default. Also split:
                // ca-ethiopic keeps the class-to-glyph value (40) at wght 0.
                "qhwee-ethiopic ca-ethiopic: [40, 30]",
                "qhwee-ethiopic cee-ethiopic: [30, 30]",
                // Uniform override: the class-to-glyph exceptions cover *every*
                // member of @uoRight equally (one per member, same value), so
                // both cells carry the agreed value [30, 70] -- not the
                // class-to-class value (50) the backfill produced where the
                // glyph-to-class exception is absent (which would shadow the
                // class-to-glyph exceptions at wght 0 -- a phantom even though
                // no two cells disagree). Per-glyph pairs, one per member: a
                // mixed glyph/class pair enumerates to those exact rules in the
                // lookup builder anyway.
                "uoA uoX: [30, 70]",
                "uoA uoY: [30, 70]",
                // The remaining pairs are untouched by the cell-level resolution;
                // where a master omits one, the aligned value comes from the
                // class-to-class backfill, which is correct for these kinds.
                "@side1.GRK_iotaRight iotapsilioxia: [20, 30]",
                "@side1.ethi_qhee ca-ethiopic: [40, 50]",
                "@side1.uoLeft uoX: [30, 50]",
                "@side1.uoLeft uoY: [30, 50]",
                "@side1.GRK_iotaRight @side2.GRK_iotaLeft: [60, 50]",
                "@side1.ethi_qhee @side2.ethi_ca: [30, 50]",
                "@side1.uoLeft @side2.uoRight: [50, 50]",
            ]
        );
    }

    /// Dump the resolved variable kern pairs as "first second: [v0, .., vN]"
    /// lines, values in source location order. Pairs are listed the way the
    /// kern feature orders its rules, most specific kind first -- glyph-glyph,
    /// glyph-class, class-glyph, class-class -- then by name.
    fn dump_kern_adjustments(result: &TestCompile) -> Vec<String> {
        let all_kerns = result.be_context.all_kerning_pairs.get();
        let mut kerns: Vec<(KernPair, Vec<(f64, f64)>)> = all_kerns
            .adjustments
            .iter()
            .map(|(pair, adj)| {
                let mut values: Vec<(f64, f64)> = adj
                    .iter()
                    .map(|(loc, val)| (loc.iter().map(|(_, v)| v.to_f64()).next().unwrap(), val.0))
                    .collect();
                values.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
                (pair.clone(), values)
            })
            .collect();
        kerns.sort_by(|(a, _), (b, _)| {
            (a.0.is_group(), a.1.is_group(), a).cmp(&(b.0.is_group(), b.1.is_group(), b))
        });
        kerns
            .iter()
            .map(|((first, second), values)| {
                let values = values
                    .iter()
                    .map(|(_, val)| val.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{first} {second}: [{values}]")
            })
            .collect()
    }

    /// Dump the output kern classes as "@group = [member ..]" lines.
    fn dump_kern_groups(result: &TestCompile) -> Vec<String> {
        let all_kerns = result.be_context.all_kerning_pairs.get();
        let glyph_order = result.fe_context.glyph_order.get();
        all_kerns
            .groups
            .iter()
            .map(|(group, glyphs)| {
                let glyphs = glyphs
                    .iter()
                    .map(|gid| {
                        glyph_order
                            .glyph_name(gid.to_u32() as usize)
                            .unwrap()
                            .to_string()
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("@{group} = [{glyphs}]")
            })
            .collect()
    }

    // Kern fixtures are generated, not checked in: masters share identical
    // box glyphs and differ only in groups/kerning, so the semantic input
    // sits right beside the assertions.

    /// (group name, members)
    type KernGroupsDsl<'a> = &'a [(&'a str, &'a [&'a str])];
    /// (side1, [(side2, value)])
    type KernPairsDsl<'a> = &'a [(&'a str, &'a [(&'a str, i32)])];

    #[derive(Clone, Copy)]
    struct KernMaster<'a> {
        style: &'a str,
        xvalue: u32,
        groups: KernGroupsDsl<'a>,
        /// None = kernless master (no kerning.plist at all)
        kerning: Option<KernPairsDsl<'a>>,
    }

    fn kern_plist(body: String) -> String {
        format!(
            "<?xml version='1.0' encoding='UTF-8'?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n{body}</plist>\n"
        )
    }

    fn kern_groups_plist(groups: KernGroupsDsl) -> String {
        let mut body = String::from("  <dict>\n");
        for (name, members) in groups {
            body.push_str(&format!("    <key>{name}</key>\n    <array>\n"));
            for member in *members {
                body.push_str(&format!("      <string>{member}</string>\n"));
            }
            body.push_str("    </array>\n");
        }
        body.push_str("  </dict>\n");
        kern_plist(body)
    }

    fn kern_kerning_plist(pairs: KernPairsDsl) -> String {
        let mut body = String::from("  <dict>\n");
        for (side1, entries) in pairs {
            body.push_str(&format!("    <key>{side1}</key>\n    <dict>\n"));
            for (side2, value) in *entries {
                body.push_str(&format!(
                    "      <key>{side2}</key>\n      <integer>{value}</integer>\n"
                ));
            }
            body.push_str("    </dict>\n");
        }
        body.push_str("  </dict>\n");
        kern_plist(body)
    }

    fn kern_glif(name: &str, codepoint: Option<u32>) -> String {
        let unicode = codepoint
            .map(|cp| format!("  <unicode hex=\"{cp:04X}\"/>\n"))
            .unwrap_or_default();
        format!(
            "<?xml version='1.0' encoding='UTF-8'?>\n\
             <glyph name=\"{name}\" format=\"2\">\n\
             \x20 <advance width=\"600\"/>\n\
             {unicode}\
             \x20 <outline>\n\
             \x20   <contour>\n\
             \x20     <point x=\"50\" y=\"0\" type=\"line\"/>\n\
             \x20     <point x=\"550\" y=\"0\" type=\"line\"/>\n\
             \x20     <point x=\"550\" y=\"700\" type=\"line\"/>\n\
             \x20     <point x=\"50\" y=\"700\" type=\"line\"/>\n\
             \x20   </contour>\n\
             \x20 </outline>\n\
             </glyph>\n"
        )
    }

    /// Write a wght designspace whose masters share identical box glyphs and
    /// differ only in kern groups/kerning; returns the designspace path.
    fn write_kern_fixture(
        dir: &Path,
        family: &str,
        glyphs: &[&str],
        masters: &[KernMaster],
    ) -> PathBuf {
        for master in masters {
            let ufo = dir.join(format!("{family}-{}.ufo", master.style));
            let glyphs_dir = ufo.join("glyphs");
            fs::create_dir_all(&glyphs_dir).unwrap();
            fs::write(
                ufo.join("metainfo.plist"),
                kern_plist(
                    "  <dict>\n\
                     \x20   <key>creator</key>\n\
                     \x20   <string>com.github.fonttools.ufoLib</string>\n\
                     \x20   <key>formatVersion</key>\n\
                     \x20   <integer>3</integer>\n\
                     \x20 </dict>\n"
                        .into(),
                ),
            )
            .unwrap();
            fs::write(
                ufo.join("layercontents.plist"),
                kern_plist(
                    "  <array>\n\
                     \x20   <array>\n\
                     \x20     <string>public.default</string>\n\
                     \x20     <string>glyphs</string>\n\
                     \x20   </array>\n\
                     \x20 </array>\n"
                        .into(),
                ),
            )
            .unwrap();
            fs::write(
                ufo.join("fontinfo.plist"),
                kern_plist(format!(
                    "  <dict>\n\
                     \x20   <key>ascender</key>\n\
                     \x20   <integer>800</integer>\n\
                     \x20   <key>capHeight</key>\n\
                     \x20   <integer>700</integer>\n\
                     \x20   <key>descender</key>\n\
                     \x20   <integer>-200</integer>\n\
                     \x20   <key>familyName</key>\n\
                     \x20   <string>{family}</string>\n\
                     \x20   <key>styleName</key>\n\
                     \x20   <string>{}</string>\n\
                     \x20   <key>unitsPerEm</key>\n\
                     \x20   <integer>1000</integer>\n\
                     \x20   <key>xHeight</key>\n\
                     \x20   <integer>500</integer>\n\
                     \x20 </dict>\n",
                    master.style
                )),
            )
            .unwrap();
            let mut order = String::from(
                "  <dict>\n\
                 \x20   <key>public.glyphOrder</key>\n\
                 \x20   <array>\n\
                 \x20     <string>.notdef</string>\n",
            );
            for glyph in glyphs {
                order.push_str(&format!("      <string>{glyph}</string>\n"));
            }
            order.push_str("    </array>\n  </dict>\n");
            fs::write(ufo.join("lib.plist"), kern_plist(order)).unwrap();
            let mut contents = String::from(
                "  <dict>\n    <key>.notdef</key>\n    <string>_notdef.glif</string>\n",
            );
            for glyph in glyphs {
                contents.push_str(&format!(
                    "    <key>{glyph}</key>\n    <string>{glyph}_.glif</string>\n"
                ));
            }
            contents.push_str("  </dict>\n");
            fs::write(glyphs_dir.join("contents.plist"), kern_plist(contents)).unwrap();
            fs::write(glyphs_dir.join("_notdef.glif"), kern_glif(".notdef", None)).unwrap();
            for glyph in glyphs {
                let codepoint = glyph.chars().next().unwrap() as u32;
                fs::write(
                    glyphs_dir.join(format!("{glyph}_.glif")),
                    kern_glif(glyph, Some(codepoint)),
                )
                .unwrap();
            }
            fs::write(ufo.join("groups.plist"), kern_groups_plist(master.groups)).unwrap();
            if let Some(pairs) = master.kerning {
                fs::write(ufo.join("kerning.plist"), kern_kerning_plist(pairs)).unwrap();
            }
        }
        let mut sources = String::new();
        for master in masters {
            sources.push_str(&format!(
                "    <source filename=\"{family}-{style}.ufo\" \
                 familyname=\"{family}\" stylename=\"{style}\">\n\
                 \x20     <location>\n\
                 \x20       <dimension name=\"Weight\" xvalue=\"{x}\"/>\n\
                 \x20     </location>\n\
                 \x20   </source>\n",
                style = master.style,
                x = master.xvalue
            ));
        }
        let designspace = dir.join(format!("{family}.designspace"));
        fs::write(
            &designspace,
            format!(
                "<?xml version='1.0' encoding='UTF-8'?>\n\
                 <designspace format=\"5.0\">\n\
                 \x20 <axes>\n\
                 \x20   <axis tag=\"wght\" name=\"Weight\" minimum=\"0\" \
                 maximum=\"1000\" default=\"0\"/>\n\
                 \x20 </axes>\n\
                 \x20 <sources>\n\
                 {sources}\x20 </sources>\n\
                 </designspace>\n"
            ),
        )
        .unwrap();
        designspace
    }

    const DIVERGENT_GLYPHS: &[&str] = &["A", "B", "C", "D", "E", "H", "T", "W", "X", "Y", "Z"];

    const DIVERGENT_REGULAR: KernMaster = KernMaster {
        style: "Regular",
        xvalue: 0,
        groups: &[
            ("public.kern1.in_both", &["C", "D", "E"]),
            ("public.kern2.in_both", &["X", "W", "Y"]),
        ],
        kerning: Some(&[
            ("A", &[("public.kern2.in_both", 100)]),
            (
                "public.kern1.in_both",
                &[("T", 200), ("public.kern2.in_both", 300)],
            ),
        ]),
    };

    const DIVERGENT_BOLD: KernMaster = KernMaster {
        style: "Bold",
        xvalue: 1000,
        groups: &[
            ("public.kern1.bold_only_e", &["E"]),
            ("public.kern1.in_both", &["C", "D", "H"]),
            ("public.kern2.bold_only_y", &["Y"]),
            ("public.kern2.bold_only_z", &["Z"]),
            ("public.kern2.in_both", &["X", "W"]),
        ],
        kerning: Some(&[
            (
                "A",
                &[
                    ("public.kern2.bold_only_y", -50),
                    ("public.kern2.in_both", 100),
                ],
            ),
            ("B", &[("public.kern2.bold_only_z", -30)]),
            (
                "public.kern1.bold_only_e",
                &[("T", -60), ("public.kern2.bold_only_y", -10)],
            ),
            (
                "public.kern1.in_both",
                &[("T", 200), ("public.kern2.in_both", 300)],
            ),
        ]),
    };

    // Two masters can partition glyphs into kerning groups *differently*: a
    // glyph in one group at the default master can be in another group (or no
    // group, or a group that only exists in that master) elsewhere. Each
    // master's kerning must be resolved against that master's own groups, and
    // the output classes refined into the common per-master partition, so the
    // variable pair carries the value the source actually resolves to at every
    // location. fontc used to read only the default master's groups.plist, so
    // a master-specific group was dropped ("not a valid group name; ignored")
    // and a divergent glyph silently took the default master's grouping
    // everywhere. This mirrors the equivalent fix in ufo2ft's
    // kernFeatureWriter and the reconciliation in fontTools' varLib merger.
    // See https://github.com/googlefonts/fontc/issues/339 and
    // https://github.com/googlefonts/ufo2ft/issues/992.
    #[test]
    fn divergent_kern_groups_resolved_against_each_master() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let tmp = tempdir().unwrap();
        let designspace = write_kern_fixture(
            tmp.path(),
            "DivergentKernGroups",
            DIVERGENT_GLYPHS,
            &[DIVERGENT_REGULAR, DIVERGENT_BOLD],
        );
        let result = TestCompile::compile_source(designspace.to_str().unwrap());
        let kerns = dump_kern_adjustments(&result);

        // Second side: Y moves out of @kern2.in_both into @kern2.bold_only_y.
        // The refinement keeps {X, W} as @side2.in_both and splits Y into its
        // own single-glyph class -- a class, not a bare glyph, so it stays in
        // the class-based PairPos subtable the way the varLib.merge path
        // compiles it. The glyph-to-class (A, @kern2.in_both) is a per-glyph
        // exception and instead resolves member by member over the membership
        // union: X and W carry [100, 100] while Y picks up the Bold
        // (A, @kern2.bold_only_y) = -50. Z is grouped only at Bold; (B, Z)
        // must surface that orphan as [0, -30].
        //
        // First side, the mirror case: E moves to @kern1.bold_only_e, and H
        // joins @kern1.in_both only at Bold. {C, D} stays @side1.in_both; each
        // refined class resolves at class level against each master's own
        // groups, so (@side1.bold_only_e, T) picks up the Bold
        // (@kern1.bold_only_e, T) = -60 and (@side1.in_both_1, T) is 0 at
        // Regular, where H is in no kerned group.
        //
        // Both sides at once: (@kern1.in_both, @kern2.in_both) refines to the
        // cross product of the per-side refined classes, minus
        // (@side1.in_both_1, @side2.bold_only_y), which resolves to zero
        // everywhere and a zero class-class pair overrides nothing.
        // (@side1.bold_only_e, @side2.bold_only_y) resolves to [300, -10] via
        // the Bold (@kern1.bold_only_e, @kern2.bold_only_y) exception --
        // reached identically from both the (in_both, in_both) cross-product
        // and the (bold_only_e, bold_only_y) key, a check on idempotent
        // emission.
        assert_eq!(
            kerns,
            vec![
                "A W: [100, 100]".to_string(),
                "A X: [100, 100]".to_string(),
                "A Y: [100, -50]".to_string(),
                "B Z: [0, -30]".to_string(),
                "@side1.bold_only_e T: [200, -60]".to_string(),
                "@side1.in_both T: [200, 200]".to_string(),
                "@side1.in_both_1 T: [0, 200]".to_string(),
                "@side1.bold_only_e @side2.bold_only_y: [300, -10]".to_string(),
                "@side1.bold_only_e @side2.in_both: [300, 0]".to_string(),
                "@side1.in_both @side2.bold_only_y: [300, 0]".to_string(),
                "@side1.in_both @side2.in_both: [300, 300]".to_string(),
                "@side1.in_both_1 @side2.in_both: [0, 300]".to_string(),
            ]
        );

        assert_eq!(
            dump_kern_groups(&result),
            vec![
                "@side1.bold_only_e = [E]".to_string(),
                "@side1.in_both = [C D]".to_string(),
                "@side1.in_both_1 = [H]".to_string(),
                "@side2.bold_only_y = [Y]".to_string(),
                "@side2.bold_only_z = [Z]".to_string(),
                "@side2.in_both = [W X]".to_string(),
            ]
        );
    }

    // How the kernless-master skip
    // (https://github.com/googlefonts/ufo2ft/issues/995) interacts with the
    // group reconciliation above
    // (https://github.com/googlefonts/ufo2ft/issues/992): a non-default
    // *kernless* master with *divergent* kern groups is skipped before group
    // reconciliation (its location never enters KerningLocations, so
    // no KernInstance is built for it), so its groups can neither zero the
    // class kern nor make grouped glyphs look divergent. Mirrors ufo2ft's
    // test_variable_kern_kernless_master_with_groups_matches_varlib.
    //
    // A kernless Medium master with deliberately divergent groups: X grouped
    // with Y (excluding W), C isolated from D. The reconciled output must be
    // byte-for-byte the two-master result. Parity with fontmake on the
    // three-master build is confirmed identical via ttx_diff against
    // ufo2ft 3.9.0, which fixes both issues.
    const DIVERGENT_KERNLESS_MEDIUM: KernMaster = KernMaster {
        style: "Medium",
        xvalue: 500,
        groups: &[
            ("public.kern1.in_both", &["C"]),
            ("public.kern1.medium_only_d", &["D"]),
            ("public.kern2.in_both", &["X", "Y"]),
            ("public.kern2.medium_only_w", &["W"]),
        ],
        kerning: None,
    };

    #[test]
    fn kernless_master_divergent_groups_do_not_reach_reconciliation() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let tmp = tempdir().unwrap();
        let two = write_kern_fixture(
            &tmp.path().join("two"),
            "DivergentKernGroups",
            DIVERGENT_GLYPHS,
            &[DIVERGENT_REGULAR, DIVERGENT_BOLD],
        );
        let three = write_kern_fixture(
            &tmp.path().join("three"),
            "DivergentKernGroups",
            DIVERGENT_GLYPHS,
            &[DIVERGENT_REGULAR, DIVERGENT_KERNLESS_MEDIUM, DIVERGENT_BOLD],
        );
        let two_master = TestCompile::compile_source(two.to_str().unwrap());
        let with_kernless = TestCompile::compile_source(three.to_str().unwrap());
        assert_eq!(
            dump_kern_adjustments(&with_kernless),
            dump_kern_adjustments(&two_master),
            "kernless divergent-groups master must not change the reconciled adjustments"
        );
        assert_eq!(
            dump_kern_groups(&with_kernless),
            dump_kern_groups(&two_master),
            "kernless divergent-groups master must not change the reconciled classes"
        );
    }

    // The refinement must match the partition varLib's merger computes from
    // the compiled per-master ClassDefs. P and Q are grouped together in
    // every master, so they stay one class. U and V are grouped apart at
    // Bold, but no kerning references either group: compiled ClassDefs only
    // contain kerned glyphs, so varLib sees both as class 0 at Bold and keeps
    // them in one class -- the refinement must too, ignoring the unkerned
    // distinction. And the (@kern1.in_both, P) = 5 exception must stay a
    // per-glyph pair, not smear over P's whole refined class.
    // See https://github.com/googlefonts/fontc/issues/339 and
    // https://github.com/googlefonts/ufo2ft/issues/992.
    #[test]
    fn regrouped_kern_groups_refine_by_kerned_signature() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let tmp = tempdir().unwrap();
        let designspace = write_kern_fixture(
            tmp.path(),
            "RegroupedKernGroups",
            &["C", "D", "G", "P", "Q", "U", "V", "W"],
            &[
                KernMaster {
                    style: "Regular",
                    xvalue: 0,
                    groups: &[
                        ("public.kern1.in_both", &["C", "D"]),
                        ("public.kern2.in_both", &["P", "Q", "U", "V", "W"]),
                        ("public.kern2.regular_only_g", &["G"]),
                    ],
                    kerning: Some(&[(
                        "public.kern1.in_both",
                        &[
                            ("public.kern2.in_both", 100),
                            ("public.kern2.regular_only_g", 0),
                        ],
                    )]),
                },
                KernMaster {
                    style: "Bold",
                    xvalue: 1000,
                    groups: &[
                        ("public.kern1.in_both", &["C", "D"]),
                        ("public.kern2.bold_only_pq", &["P", "Q"]),
                        ("public.kern2.bold_unkerned_u", &["U"]),
                        ("public.kern2.bold_unkerned_v", &["V"]),
                        ("public.kern2.in_both", &["W"]),
                    ],
                    kerning: Some(&[(
                        "public.kern1.in_both",
                        &[
                            ("P", 5),
                            ("public.kern2.bold_only_pq", -40),
                            ("public.kern2.in_both", 150),
                        ],
                    )]),
                },
            ],
        );
        let result = TestCompile::compile_source(designspace.to_str().unwrap());

        // W stays @side2.in_both; {P, Q} resolve the Bold
        // (@kern1.in_both, @kern2.bold_only_pq) = -40 as one class, with the
        // (@kern1.in_both, P) = 5 exception emitted as its own pair; {U, V}
        // resolve to 0 at Bold as @side2.in_both_1.
        //
        // The Regular (@kern1.in_both, @kern2.regular_only_g) = 0 emits
        // nothing: a zero class-to-class pair overrides nothing.
        assert_eq!(
            dump_kern_adjustments(&result),
            vec![
                "@side1.in_both P: [100, 5]".to_string(),
                "@side1.in_both @side2.bold_only_pq: [100, -40]".to_string(),
                "@side1.in_both @side2.in_both: [100, 150]".to_string(),
                "@side1.in_both @side2.in_both_1: [100, 0]".to_string(),
            ]
        );

        // bold_unkerned_u, bold_unkerned_v, and regular_only_g are refined but
        // never referenced by an output pair; their refined classes sit unused
        // in the class map and stay out of the font.
        assert_eq!(
            dump_kern_groups(&result),
            vec![
                "@side1.in_both = [C D]".to_string(),
                "@side2.bold_only_pq = [P Q]".to_string(),
                "@side2.bold_unkerned_u = [U]".to_string(),
                "@side2.bold_unkerned_v = [V]".to_string(),
                "@side2.in_both = [W]".to_string(),
                "@side2.in_both_1 = [U V]".to_string(),
                "@side2.regular_only_g = [G]".to_string(),
            ]
        );
    }

    fn assert_intermediate_layer(src: &str) {
        let result = TestCompile::compile_source(src);
        let font = result.font();

        assert_eq!(
            vec!["CPHT", "wght"],
            font.fvar()
                .unwrap()
                .axes()
                .unwrap()
                .iter()
                .map(|a| a.axis_tag().to_string())
                .collect::<Vec<_>>()
        );

        // Confirm movement on the wght axis is as expected:
        // glyph "i" (char 0x69) defines three masters at wght=400, 700 and 900
        assert_eq!(
            vec![
                Rect::new(239.0, 0.0, 364.0, 705.0),
                Rect::new(213.0, 0.0, 388.0, 737.0),
                Rect::new(191.0, 0.0, 410.0, 761.0),
            ],
            vec![
                cbox_of_char(0x69, &font, vec![0.0, 0.0]), // CPHT=700, wght=400
                cbox_of_char(0x69, &font, vec![0.0, 0.6]), // CPHT=700, wght=700
                cbox_of_char(0x69, &font, vec![0.0, 1.0]), // CPHT=700, wght=900
            ]
        );

        // glyph "I" (char 0x49) only defines two masters along wght at 400 and 900
        // (and default CPHT=700) so wght=700 should be interpolated between them.
        assert_eq!(
            vec![
                Rect::new(231.0, 0.0, 364.0, 700.0),
                Rect::new(195.0, 0.0, 400.0, 700.0),
                Rect::new(171.0, 0.0, 424.0, 700.0),
            ],
            vec![
                cbox_of_char(0x49, &font, vec![0.0, 0.0]), // CPHT=700, wght=400
                cbox_of_char(0x49, &font, vec![0.0, 0.6]), // CPHT=700, wght=700
                cbox_of_char(0x49, &font, vec![0.0, 1.0]), // CPHT=700, wght=900
            ]
        );

        // glyph "I" also defines two additional ('virtual') masters along CPHT at 600 and 800
        // (and default wght=400), check that the cap-height (bbox.yMax) matches that throughout
        // the wght axis.
        assert_eq!(
            vec![
                Rect::new(231.0, 0.0, 364.0, 600.0),
                Rect::new(171.0, 0.0, 424.0, 600.0),
                Rect::new(231.0, 0.0, 364.0, 800.0),
                Rect::new(171.0, 0.0, 424.0, 800.0),
            ],
            vec![
                cbox_of_char(0x49, &font, vec![-1.0, 0.0]), // CPHT=600, wght=400
                cbox_of_char(0x49, &font, vec![-1.0, 1.0]), // CPHT=600, wght=900
                cbox_of_char(0x49, &font, vec![1.0, 0.0]),  // CPHT=800, wght=400
                cbox_of_char(0x49, &font, vec![1.0, 1.0]),  // CPHT=800, wght=900
            ]
        );

        // interediate glyph layers are expected to be ignored when building variations
        // for global font metrics or OpenType Layout features; the "IntermediateLayer" test
        // font contains a kerning pair between 'i' and 'i', defined at Regular (wght=400 or 0.0)
        // and Black (wght=900 or 1.0 normalized); the fact that 'i' or other glyphs define
        // additional intermediate layers should not influence the GDEF variation regions used
        // for GPOS kerning:
        // https://github.com/googlefonts/fontc/issues/407
        let gdef = font.gdef().unwrap();
        let varstore = gdef.item_var_store().unwrap().unwrap();
        let regions = varstore
            .variation_region_list()
            .unwrap()
            .variation_regions();
        assert_eq!(regions.len(), 1);
        let region_coords = regions
            .get(0)
            .unwrap()
            .region_axes()
            .iter()
            .map(|coords| {
                [
                    coords.start_coord().to_f32(),
                    coords.peak_coord().to_f32(),
                    coords.end_coord().to_f32(),
                ]
            })
            .collect::<Vec<_>>();
        assert_eq!(region_coords, vec![[0.0, 0.0, 0.0], [0.0, 1.0, 1.0]]);
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0]);
        assert_eq!(vec![vec![-350]], delta_sets(&vardata));
    }

    #[test]
    fn intermediate_layer_in_glyphs2() {
        // https://github.com/googlefonts/fontc/issues/62
        assert_intermediate_layer("glyphs2/IntermediateLayer.glyphs");
    }

    #[test]
    fn intermediate_layer_in_glyphs3() {
        // https://github.com/googlefonts/fontc/issues/62
        assert_intermediate_layer("glyphs3/IntermediateLayer.glyphs");
    }

    #[test]
    fn intermediate_layer_in_designspace() {
        // https://github.com/googlefonts/fontc/issues/400
        assert_intermediate_layer("designspace_from_glyphs/IntermediateLayer.designspace");
    }

    #[test]
    fn empty_glyph_is_zero_length() {
        let result = TestCompile::compile_source("glyphs2/WghtVar.glyphs");
        let space_idx = result.get_glyph_index("space").unwrap() as usize;
        let font = result.font();

        let is_long = match font.head().unwrap().index_to_loc_format() {
            0 => false,
            1 => true,
            _ => panic!("Unrecognized loca format"),
        };
        let loca = font.loca(is_long).unwrap();
        assert_eq!(
            loca.get_raw(space_idx).unwrap(),
            loca.get_raw(space_idx + 1).unwrap(),
            "space has no outline and should take 0 bytes of glyf"
        );
    }

    fn assert_no_compile_features(source: &str, table_tags: &[&[u8; 4]]) {
        // default is to skip_features=false
        let default_result = TestCompile::compile_source(source);

        let nofea_result = TestCompile::compile(source, |mut args| {
            args.skip_features = true;
            args
        });

        let font_with_fea = default_result.font();
        let font_without_fea = nofea_result.font();

        for table_tag in table_tags {
            let tag = Tag::new(table_tag);
            assert!(
                font_with_fea.data_for_tag(tag).is_some(),
                "Expected font built from {source} with fea to have {tag}"
            );
            assert!(
                font_without_fea.data_for_tag(tag).is_none(),
                "Expected font build from {source} without fea to not have {tag}"
            );
        }
    }

    #[test]
    fn no_compile_features_from_glyphs_2() {
        assert_no_compile_features("glyphs2/WghtVar.glyphs", &[b"GDEF", b"GPOS"]);
    }

    #[test]
    fn no_compile_features_from_glyphs_3() {
        assert_no_compile_features("glyphs3/WghtVar.glyphs", &[b"GDEF", b"GPOS"]);
    }

    #[test]
    fn no_compile_features_from_ufo() {
        assert_no_compile_features(
            "designspace_from_glyphs/WghtVar.designspace",
            &[b"GDEF", b"GPOS"],
        );
        assert_no_compile_features("static.designspace", &[b"GPOS", b"GSUB"]);
    }

    #[test]
    fn compile_simple_glyph_keep_direction() {
        let source = "glyphs3/WghtVar.glyphs";

        // first compile with default args (keep_direction=false)
        let default_result = TestCompile::compile_source(source);

        let ir_glyph = default_result.read_ir_glyph("hyphen");
        let ir_default_instance = ir_glyph.default_instance();
        assert_eq!(
            &ir_default_instance.contours[0].to_svg(),
            "M131,330 L131,250 L470,250 L470,330 L131,330 Z"
        );

        let RawGlyph::Simple(glyph) = default_result.read_be_glyph("hyphen") else {
            panic!("Expected a simple glyph");
        };

        // point order in the compiled glyph is reversed compared to the IR glyph
        // while the starting point is the same
        assert_eq!(
            vec![
                CurvePoint::on_curve(131, 330),
                CurvePoint::on_curve(470, 330),
                CurvePoint::on_curve(470, 250),
                CurvePoint::on_curve(131, 250),
            ],
            glyph
                .contours
                .iter()
                .flat_map(|c| c.iter())
                .copied()
                .collect::<Vec<_>>()
        );
        drop(default_result); // let's not use that by mistake

        // recompile with --keep-direction
        let keep_direction_result = TestCompile::compile(source, |mut args| {
            args.flags |= Flags::KEEP_DIRECTION;
            args
        });

        let RawGlyph::Simple(glyph) = keep_direction_result.read_be_glyph("hyphen") else {
            panic!("Expected a simple glyph");
        };

        // order/starting point in the compiled glyph are the same as in the IR glyph
        assert_eq!(
            vec![
                CurvePoint::on_curve(131, 330),
                CurvePoint::on_curve(131, 250),
                CurvePoint::on_curve(470, 250),
                CurvePoint::on_curve(470, 330),
            ],
            glyph
                .contours
                .iter()
                .flat_map(|c| c.iter())
                .copied()
                .collect::<Vec<_>>()
        );
    }

    fn delta_sets(var_data: &ItemVariationData) -> Vec<Vec<i32>> {
        (0..var_data.item_count())
            .map(|i| var_data.delta_set(i).collect::<Vec<_>>())
            .collect()
    }

    fn assert_var_regions<'a>(
        varstore: &ItemVariationStore<'a>,
        expected_regions: &Vec<Vec<[f32; 3]>>,
    ) {
        let regions = varstore
            .variation_region_list()
            .unwrap()
            .variation_regions();
        let actual_regions = regions
            .iter()
            .map(|region| {
                region
                    .expect("To access regions")
                    .region_axes()
                    .iter()
                    .map(|coords| {
                        [
                            coords.start_coord().to_f32(),
                            coords.peak_coord().to_f32(),
                            coords.end_coord().to_f32(),
                        ]
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(*expected_regions, actual_regions);
    }

    /// Copy source dir to temp dir, typically so you can modify it
    fn copy_source(raw_src_dir: &str) -> TempDir {
        let mut src_dir = testdata_dir();
        src_dir.push(raw_src_dir);
        assert!(src_dir.is_dir(), "No {src_dir:?}");

        let temp_dir = TempDir::new().unwrap();

        let mut frontier = vec![(src_dir, temp_dir.path().to_path_buf())];
        while let Some((src, dst)) = frontier.pop() {
            if src.is_dir() {
                for e in fs::read_dir(&src).unwrap() {
                    let e = e.unwrap();
                    let src = e.path();
                    let mut dst = dst.clone();
                    dst.push(src.file_name().unwrap());
                    if src.is_dir() {
                        fs::create_dir(&dst).unwrap();
                    }
                    frontier.push((src, dst));
                }
            }
            if src.is_file() {
                fs::copy(src, dst).unwrap();
            }
        }
        temp_dir
    }

    #[test]
    fn no_vvar_without_build_vertical() {
        let temp_dir = copy_source("HVVAR/SingleModel_Direct");
        let mut src = temp_dir.path().to_path_buf();

        // Destory the fields that trigger vertical
        let mut fontinfo_file = src.clone();
        fontinfo_file.push("SingleModelDirect-Regular.ufo/fontinfo.plist");
        let mut fontinfo = fs::read_to_string(&fontinfo_file).unwrap();
        // Why name things symmetrically, that would be too easy
        fontinfo = fontinfo.replace("openTypeVheaVertTypo", "openTypeHhea");
        fs::write(&fontinfo_file, &fontinfo).unwrap();

        // Compile and observe we are not vertical
        src.push("SingleModelDirect.designspace");
        let mut result = TestCompile::new(src.to_str().unwrap(), |o| o);
        result.run();

        assert!(
            !result.fe_context.static_metadata.get().build_vertical,
            "build_vertical is set?!"
        );
    }

    #[test]
    fn compile_vvar_single_model_direct_varstore() {
        // All glyphs define the same locations (single model is ok) so a direct
        // VarStore (without a mapping) can be built. In this particular case, this
        // turns out to be more compact than the equivalent indirect VarStore
        // so we check it gets preferred over the latter.
        let result =
            TestCompile::compile_source("HVVAR/SingleModel_Direct/SingleModelDirect.designspace");

        // It's frightfully confusing if build_vertical wound up off
        assert!(
            result.fe_context.static_metadata.get().build_vertical,
            "build_vertical is false?!"
        );

        let font = result.font();
        let num_glyphs = font.maxp().unwrap().num_glyphs();
        assert_eq!(num_glyphs, 14);

        let vvar = font.vvar().unwrap();
        let varstore = vvar.item_variation_store().unwrap();

        assert_eq!(
            varstore.variation_region_list().unwrap().region_count(),
            1,
            "Should have 1 variation region for the wght axis"
        );

        // We expect one ItemVariationData and one delta set per glyph
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0]);
        assert_eq!(vardata.item_count(), num_glyphs);
        assert_eq!(
            vec![
                vec![0],
                vec![50],
                vec![50],
                vec![50],
                vec![50],
                vec![50],
                vec![50],
                vec![50],
                vec![50],
                vec![50],
                vec![50],
                vec![0],
                vec![0],
                vec![0],
            ],
            delta_sets(&vardata)
        );

        assert!(
            vvar.advance_height_mapping().is_none(),
            "Should have NO advance height mapping for direct VarStore"
        );
    }

    #[test]
    fn compile_vvar_single_model_indirect_varstore() {
        // This is the same as SingleModel_Direct but with additional 10 glyphs that
        // share the same deltas (a number we found empirically), enough to tip
        // the balance and make an indirect store more compact despite the overhead
        // of the additional DeltaSetIndexMap.
        let result = TestCompile::compile_source(
            "HVVAR/SingleModel_Indirect/SingleModelIndirect.designspace",
        );
        let font = result.font();
        let num_glyphs = font.maxp().unwrap().num_glyphs();
        assert_eq!(num_glyphs, 24);

        let vvar = font.vvar().unwrap();
        let varstore = vvar.item_variation_store().unwrap();

        assert_eq!(
            varstore
                .variation_region_list()
                .unwrap()
                .variation_regions()
                .len(),
            1
        );
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0]);

        // Only 2 unique delta sets for vertical metrics:
        // - delta 0 for glyphs with no vertical variation
        // - delta 50 for glyphs with height 1000->1050
        assert_eq!(vec![vec![0], vec![50],], delta_sets(&vardata));

        let Some(Ok(DeltaSetIndexMap::Format0(varidx_map))) = vvar.advance_height_mapping() else {
            panic!("Expected advance height mapping with DeltaSetIndexMap::Format0");
        };
        // since the last 10 glyphs have the same advance height deltas and share the same varidx,
        // the mapping omits the trailing duplicate entries
        assert_eq!(varidx_map.map_count(), num_glyphs - 10 + 1);
    }

    #[test]
    fn compile_hvar_single_model_direct_varstore() {
        // All glyphs define the same locations (single model is ok) so a direct
        // VarStore (without a mapping) can be built. In this particular case, this
        // turns out to be more compact than the equivalent indirect VarStore
        // so we check it gets preferred over the latter.
        let result =
            TestCompile::compile_source("HVVAR/SingleModel_Direct/SingleModelDirect.designspace");
        let font = result.font();
        let num_glyphs = font.maxp().unwrap().num_glyphs();
        assert_eq!(num_glyphs, 14);
        let hvar = font.hvar().unwrap();
        assert!(hvar.advance_width_mapping().is_none());

        let varstore = hvar.item_variation_store().unwrap();

        // this simple test font only has two masters (Regular [default] and Bold)
        // so we expect a single region with a single wght axis for both hvar and vvar
        assert_var_regions(&varstore, &vec![vec![[0.0, 1.0, 1.0]]]);

        // we expect one ItemVariationData and one delta set per glyph
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0]);
        assert_eq!(
            vec![
                vec![0],
                vec![100],
                vec![120],
                vec![70],
                vec![100],
                vec![120],
                vec![120],
                vec![70],
                vec![70],
                vec![120],
                vec![70],
                vec![0],
                vec![0],
                vec![0],
            ],
            delta_sets(&vardata)
        );
    }

    #[test]
    fn compile_hvar_single_model_direct_varstore_from_glyphs2_with_implicit_axes() {
        // This test font is a Glyphs 2 source without an 'Axes' custom parameter, so
        // the axes default to "Weight", "Width", and "Custom". However, the two masters
        // only define coordinates along Weight, so the other two are so-called 'point'
        // axes which don't vary and are discarded by the VariationModel. The IR Glyph
        // instances' locations still contain these static 'point' axes. When building
        // HVAR, we must prune these out lest their presence would trigger the creation
        // of a multi-model indirect VarStore where a single-model direct one would suffice.
        // https://github.com/googlefonts/fontc/issues/1256
        let result = TestCompile::compile_source("glyphs2/WghtVar_ImplicitAxes.glyphs");
        let font = result.font();
        let num_glyphs = font.maxp().unwrap().num_glyphs();
        assert_eq!(num_glyphs, 4);
        let hvar = font.hvar().unwrap();
        // we expect a 'direct' VarStore with implicit variation indices and no mapping
        assert!(hvar.advance_width_mapping().is_none());
        let varstore = hvar.item_variation_store().unwrap();
        assert_var_regions(&varstore, &vec![vec![[0.0, 1.0, 1.0]]]);
        // we expect one ItemVariationData and 4 delta sets, one per glyph
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0]);
        assert_eq!(
            vec![vec![0], vec![400], vec![200], vec![200],],
            delta_sets(&vardata)
        );
    }

    #[test]
    fn compile_hvar_single_model_indirect_varstore() {
        // This is the same as the previous font but with additional 10 glyphs that
        // share the same deltas (the number was found empirically), enough to tip
        // the balance and make an indirect store more compact despite the overhead
        // of the additional DeltaSetIndexMap.
        let result = TestCompile::compile_source(
            "HVVAR/SingleModel_Indirect/SingleModelIndirect.designspace",
        );
        let font = result.font();
        let num_glyphs = font.maxp().unwrap().num_glyphs();
        assert_eq!(num_glyphs, 24);
        let hvar = font.hvar().unwrap();
        let varstore = hvar.item_variation_store().unwrap();
        assert_eq!(
            varstore
                .variation_region_list()
                .unwrap()
                .variation_regions()
                .len(),
            1
        );
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0]);
        assert_eq!(
            vec![vec![0], vec![70], vec![100], vec![120],],
            delta_sets(&vardata)
        );
        let Some(Ok(DeltaSetIndexMap::Format0(varidx_map))) = hvar.advance_width_mapping() else {
            panic!("Expected advance width mapping with DeltaSetIndexMap::Format0");
        };
        // since the last 10 glyphs have the same advance width deltas and share the same varidx,
        // the mapping omits the trailing duplicate entries
        assert_eq!(varidx_map.map_count(), num_glyphs - 10 + 1);
    }

    enum MetricVariationTable<'a> {
        Hvar(write_fonts::read::tables::hvar::Hvar<'a>),
        Vvar(write_fonts::read::tables::vvar::Vvar<'a>),
    }

    struct AdvanceDeltaReader<'a> {
        table: MetricVariationTable<'a>,
        glyph_order: Arc<GlyphOrder>,
    }

    impl<'a> AdvanceDeltaReader<'a> {
        fn from_hvar(
            hvar: write_fonts::read::tables::hvar::Hvar<'a>,
            glyph_order: Arc<GlyphOrder>,
        ) -> Self {
            Self {
                table: MetricVariationTable::Hvar(hvar),
                glyph_order,
            }
        }

        fn from_vvar(
            vvar: write_fonts::read::tables::vvar::Vvar<'a>,
            glyph_order: Arc<GlyphOrder>,
        ) -> Self {
            Self {
                table: MetricVariationTable::Vvar(vvar),
                glyph_order,
            }
        }

        fn advance_delta(&self, name: &str, coords: &[NormalizedCoord]) -> f64 {
            let name = GlyphName::from(name);
            let gid = self.glyph_order.glyph_id(&name).unwrap();
            let coords: Vec<F2Dot14> = coords
                .iter()
                .map(|coord| F2Dot14::from_f32(coord.to_f64() as _))
                .collect();
            match &self.table {
                MetricVariationTable::Hvar(hvar) => {
                    hvar.advance_delta(gid.into(), &coords).unwrap().to_i32() as f64
                }
                MetricVariationTable::Vvar(vvar) => {
                    vvar.advance_delta(gid.into(), &coords).unwrap().to_i32() as f64
                }
            }
        }
    }

    #[test]
    fn compile_hvar_multi_model_indirect_varstore() {
        // Some glyphs are 'sparse' and define different sets of locations, so multiple
        // sub-models are required to compute the advance width deltas.
        // FontTools always builds an indirect VarStore in this case and we do the same.
        let result =
            TestCompile::compile_source("HVVAR/MultiModel_Indirect/MultiModelIndirect.designspace");
        let font = result.font();
        let num_glyphs = font.maxp().unwrap().num_glyphs();
        assert_eq!(num_glyphs, 5);
        let hvar = font.hvar().unwrap();
        let varstore = hvar.item_variation_store().unwrap();
        // Glyph "A" defines three masters (Regular, Medium and Bold) so uses two
        // regions (the first two in the list); the rest of the glyphs only have
        // two masters so use only one region (the last one).
        assert_var_regions(
            &varstore,
            &vec![
                vec![[0.0, 0.333313, 1.0]],
                vec![[0.333313, 1.0, 1.0]],
                vec![[0.0, 1.0, 1.0]],
            ],
        );
        // in this particular test font, despite being multi-model, we still end up with
        // a single VarData subtable, filled with zeros for regions that don't apply
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0, 1, 2]);
        // 4 rows insted of 5 because gid1 and gid4 happen to share the same varidx
        assert_eq!(vardata.item_count(), 4);
        let Some(Ok(varidx_map)) = hvar.advance_width_mapping() else {
            panic!("Expected advance width mapping");
        };
        assert_eq!(
            (0..num_glyphs)
                .map(|gid| {
                    let varidx = varidx_map.get(gid as u32).unwrap();
                    assert_eq!(varidx.outer, 0);
                    varidx.inner
                })
                .collect::<Vec<_>>(),
            vec![0, 2, 3, 1, 2],
        );
        let hvar = AdvanceDeltaReader::from_hvar(hvar, result.fe_context.glyph_order.get());
        // .notdef is not variable
        assert_eq!(
            hvar.advance_delta(".notdef", &[NormalizedCoord::new(0.0)]),
            0.0
        );
        // 'space' has two masters, with Bold 100 units wider than Regular
        assert_eq!(
            hvar.advance_delta("space", &[NormalizedCoord::new(1.0)]),
            100.0
        );
        // ... so it will be exactly 50 units wider half-way in between
        assert_eq!(
            hvar.advance_delta("space", &[NormalizedCoord::new(0.5)]),
            50.0
        );
        // 'A' is 120 units wider than Regular in the Bold master
        assert_eq!(hvar.advance_delta("A", &[NormalizedCoord::new(1.0)]), 120.0);
        // ... but also has an additional Medium (wght=500, normalized 0.3333) master with
        // a delta of 70; so at normalized 0.5 (wght=550), its delta will *not* be 60
        assert_eq!(hvar.advance_delta("A", &[NormalizedCoord::new(0.5)]), 83.0);
    }

    #[test]
    fn compile_vvar_multi_model_indirect_varstore() {
        // Some glyphs are 'sparse' and define different sets of locations, so multiple
        // sub-models are required to compute the advance height deltas.
        // FontTools always builds an indirect VarStore in this case and we do the same.
        let result =
            TestCompile::compile_source("HVVAR/MultiModel_Indirect/MultiModelIndirect.designspace");
        let font = result.font();
        let num_glyphs = font.maxp().unwrap().num_glyphs();
        assert_eq!(num_glyphs, 5);
        let vvar = font.vvar().unwrap();
        let varstore = vvar.item_variation_store().unwrap();
        // Glyph "A" defines three masters (Regular, Medium and Bold) so uses two
        // regions (the first two in the list); the rest of the glyphs only have
        // two masters so use only one region (the last one).
        assert_var_regions(
            &varstore,
            &vec![
                vec![[0.0, 0.333313, 1.0]],
                vec![[0.333313, 1.0, 1.0]],
                vec![[0.0, 1.0, 1.0]],
            ],
        );
        // in this particular test font, despite being multi-model, we still end up with
        // a single VarData subtable, filled with zeros for regions that don't apply
        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(vardata.region_indexes(), &[0, 1, 2]);
        // 3 rows instead of 5 because gid1, gid3, and gid4 happen to share the same varidx
        assert_eq!(vardata.item_count(), 3);
        // .notdef has no vertical metrics variation: [0, 0, 0]
        // space, I, T have 2-master variation (Regular to Bold): [0, 0, 100]
        // A has 3-master variation (Regular to Medium to Bold): [70, 120, 0]
        assert_eq!(
            vec![vec![0, 0, 0], vec![0, 0, 100], vec![70, 120, 0],],
            delta_sets(&vardata)
        );
        let Some(Ok(varidx_map)) = vvar.advance_height_mapping() else {
            panic!("Expected advance height mapping");
        };
        assert_eq!(
            (0..num_glyphs)
                .map(|gid| {
                    let varidx = varidx_map.get(gid as u32).unwrap();
                    assert_eq!(varidx.outer, 0);
                    varidx.inner
                })
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 1, 1],
        );
        let vvar = AdvanceDeltaReader::from_vvar(vvar, result.fe_context.glyph_order.get());
        // .notdef is not variable
        assert_eq!(
            vvar.advance_delta(".notdef", &[NormalizedCoord::new(0.0)]),
            0.0
        );
        // 'space' has two masters, with Bold 100 units taller than Regular
        assert_eq!(
            vvar.advance_delta("space", &[NormalizedCoord::new(1.0)]),
            100.0
        );
        // ... so it will be exactly 50 units taller half-way in between
        assert_eq!(
            vvar.advance_delta("space", &[NormalizedCoord::new(0.5)]),
            50.0
        );
        // 'A' is 120 units taller than Regular in the Bold master
        assert_eq!(vvar.advance_delta("A", &[NormalizedCoord::new(1.0)]), 120.0);
        // ... but also has an additional Medium (wght=500, normalized 0.3333) master with
        // a delta of 70; so at normalized 0.5 (wght=550), its delta will *not* be 60
        assert_eq!(vvar.advance_delta("A", &[NormalizedCoord::new(0.5)]), 83.0);
    }

    #[test]
    fn gvar_simple_glyph_has_vertical_phantom_point_deltas() {
        // Verify that gvar includes non-zero deltas for vertical phantom points.
        // Glyphs "A" and "I" are simple glyphs with varying vertical metrics (advance height
        // and vertical origin) between Regular and Bold masters, which should produce
        // non-zero Y deltas for the vertical "top" and "bottom" phantom points.
        let result =
            TestCompile::compile_source("HVVAR/SingleModel_Direct/SingleModelDirect.designspace");

        assert!(
            result.fe_context.static_metadata.get().build_vertical,
            "build_vertical should be true for this test font"
        );

        let font = result.font();
        let gvar = font.gvar().unwrap();

        // Test with glyph "I" which has varying vertical metrics
        let glyph_order = result.fe_context.glyph_order.get();
        let glyph_name = GlyphName::from("I");
        let gid = glyph_order.glyph_id(&glyph_name).unwrap();

        let glyph_var_data = gvar
            .glyph_variation_data(gid.into())
            .unwrap()
            .expect("Glyph 'I' should have gvar variation data");

        let mut tuples = glyph_var_data.tuples();
        let first_tuple = tuples
            .next()
            .expect("Should have at least one tuple variation");
        let deltas: Vec<_> = first_tuple.deltas().collect();

        // Glyph "I" has 4 outline points, so phantom points follow after them:
        //   [4]=left horizontal, [5]=right horizontal,
        //   [6]=top vertical, [7]=bottom vertical
        assert_eq!(
            deltas.len(),
            8,
            "Should have 8 deltas (4 outline + 4 phantom points)"
        );

        // Verify that vertical phantom points have non-zero Y deltas.
        // The exact values are based on:
        // Regular: height=950, vertOrigin=850 -> Bold: height=1000, vertOrigin=870
        let top_phantom = deltas[6];
        assert_eq!(
            (top_phantom.x_delta, top_phantom.y_delta),
            (0, 20),
            "Top vertical phantom should have Y delta of 20 (vertOrigin: 850 -> 870)"
        );
        let bottom_phantom = deltas[7];
        assert_eq!(
            (bottom_phantom.x_delta, bottom_phantom.y_delta),
            (0, -30),
            "Bottom vertical phantom should have Y delta of -30 (bottom: -100 -> -130)"
        );
    }

    #[test]
    fn gvar_composite_has_vertical_phantom_point_deltas() {
        // Verify that composite glyphs include non-zero vertical phantom point deltas
        // when build_vertical=true.
        let result =
            TestCompile::compile_source("HVVAR/SingleModel_Direct/SingleModelDirect.designspace");

        assert!(
            result.fe_context.static_metadata.get().build_vertical,
            "build_vertical should be true for this test font"
        );

        let font = result.font();
        let gvar = font.gvar().unwrap();
        let glyf = font.glyf().unwrap();
        let head = font.head().unwrap();

        // Test with glyph "Aacute" which is a composite (A + acutecomb)
        let glyph_order = result.fe_context.glyph_order.get();
        let glyph_name = GlyphName::from("Aacute");
        let gid = glyph_order.glyph_id(&glyph_name).unwrap();

        let is_long = head.index_to_loc_format() == 1;
        let loca = font.loca(is_long).unwrap();
        let glyph_data = loca.get_glyf(gid.into(), &glyf).unwrap().unwrap();
        assert!(
            matches!(glyph_data, glyf::Glyph::Composite(_)),
            "Aacute should be a composite glyph"
        );

        let glyph_var_data = gvar
            .glyph_variation_data(gid.into())
            .unwrap()
            .expect("Composite glyph 'Aacute' should have gvar variation data");

        let mut tuples = glyph_var_data.tuples();
        let first_tuple = tuples
            .next()
            .expect("Should have at least one tuple variation");
        let deltas: Vec<_> = first_tuple.deltas().collect();

        // Composite glyphs have one point per component (for X/Y offset) and then the 4
        // phantom points. So for glyph "Aacute" (A + acutecomb) we have:
        //   [0]=A offset, [1]=acutecomb offset,
        //   [2]=left horiz, [3]=right horiz, [4]=top vert, [5]=bottom vert
        assert!(
            deltas.len() >= 6,
            "Should have at least 6 deltas (2 component offsets + 4 phantom points)"
        );

        // Verify that vertical phantom points have non-zero Y deltas
        // Aacute has:
        //   Regular (height=1000, vertOrigin=880) -> Bold (height=1050, vertOrigin=900)
        // thus producing the same deltas as simple glyph "I" in the previous test
        let top_phantom = deltas[4];
        assert_eq!(
            (top_phantom.x_delta, top_phantom.y_delta),
            (0, 20),
            "Top vertical phantom should have Y delta of 20 (vertOrigin: 880 -> 900)"
        );
        let bottom_phantom = deltas[5];
        assert_eq!(
            (bottom_phantom.x_delta, bottom_phantom.y_delta),
            (0, -30),
            "Bottom vertical phantom should have Y delta of -30 (bottom: -120 -> -150)"
        );
    }

    #[test]
    fn no_gvar_vertical_phantom_deltas_without_build_vertical() {
        // Verify that when build_vertical=false, vertical phantom points have zero deltas
        let result = TestCompile::compile_source("wght_var.designspace");

        assert!(
            !result.fe_context.static_metadata.get().build_vertical,
            "build_vertical should be false for this test font"
        );

        let font = result.font();
        let gvar = font.gvar().unwrap();

        let glyph_order = result.fe_context.glyph_order.get();
        let glyph_name = GlyphName::from("bar");
        let gid = glyph_order.glyph_id(&glyph_name).unwrap();

        let glyph_var_data = gvar
            .glyph_variation_data(gid.into())
            .unwrap()
            .expect("Glyph 'bar' should have gvar variation data");

        let mut tuples = glyph_var_data.tuples();
        let first_tuple = tuples.next().unwrap();
        let deltas: Vec<_> = first_tuple.deltas().collect();

        // The "bar" glyph has 4 outline points + 4 phantom points = 8 total points.
        // When build_vertical=false, the vertical phantom points (indices 6, 7) are set to
        // (0.0, 0.0) in add_phantom_points, so they produce zero deltas which IUP optimization
        // omits from the final gvar output.
        assert!(
            deltas.len() <= 6,
            "Should have at most 6 deltas if vertical phantom points are omitted"
        );
    }

    fn anchor_coords(at: AnchorTable) -> (i32, i32) {
        match at {
            AnchorTable::Format1(at) => (at.x_coordinate() as i32, at.y_coordinate() as i32),
            AnchorTable::Format2(at) => (at.x_coordinate() as i32, at.y_coordinate() as i32),
            AnchorTable::Format3(at) => (at.x_coordinate() as i32, at.y_coordinate() as i32),
        }
    }

    fn mark_base_lookups<'a>(gpos: &'a Gpos) -> Vec<MarkBasePosFormat1<'a>> {
        // If only we had more indirections
        gpos.lookup_list()
            .iter()
            .flat_map(|l| l.lookups().iter().map(|l| l.unwrap()))
            .filter_map(|l| match l {
                PositionLookup::MarkToBase(mark_base) => Some(mark_base),
                _ => None,
            })
            .flat_map(|mb| mb.subtables().iter().map(|s| s.unwrap()))
            .filter_map(|s| match s {
                MarkBasePos::Format1(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn compile_basic_gpos_mark_base() {
        let result = TestCompile::compile_source("glyphs3/WghtVar_Anchors.glyphs");
        let font = result.font();
        let gpos = font.gpos().unwrap();

        let base_gid = GlyphId::from(result.get_gid("A"));
        let macroncomb_gid = GlyphId::from(result.get_gid("macroncomb"));
        let brevecomb_gid = GlyphId::from(result.get_gid("brevecomb"));

        // If only we had more indirections
        let mark_base_lookups = mark_base_lookups(&gpos);

        let bases = mark_base_lookups
            .iter()
            .flat_map(|mb: &MarkBasePosFormat1| {
                mb.base_coverage().unwrap().iter().collect::<Vec<_>>()
            })
            .zip(
                mark_base_lookups
                    .iter()
                    .flat_map(|mb: &MarkBasePosFormat1| {
                        let base_array = mb.base_array().unwrap();
                        let data = base_array.offset_data();
                        base_array
                            .base_records()
                            .iter()
                            .map(move |r| (data, r.unwrap()))
                    })
                    .flat_map(|(data, b)| b.base_anchors(data).iter().map(|b| b.unwrap().unwrap()))
                    .map(anchor_coords),
            )
            .collect::<Vec<_>>();

        let marks = mark_base_lookups
            .iter()
            .flat_map(|mb: &MarkBasePosFormat1| {
                mb.mark_coverage().unwrap().iter().collect::<Vec<_>>()
            })
            .zip(
                mark_base_lookups
                    .iter()
                    .flat_map(|mb: &MarkBasePosFormat1| {
                        let mark_array = mb.mark_array().unwrap();
                        let data = mark_array.offset_data();
                        mb.mark_array()
                            .unwrap()
                            .mark_records()
                            .iter()
                            .map(move |mr| (data, mr))
                    })
                    .map(|(data, mr)| {
                        (
                            mr.mark_class(),
                            anchor_coords(mr.mark_anchor(data).unwrap()),
                        )
                    }),
            )
            .collect::<Vec<_>>();

        assert_eq!(
            (
                vec![(base_gid, (300, 700))],
                vec![
                    // (glyph id, (mark class, (anchor x, anchor y)))
                    (macroncomb_gid, (0, (300, 600))),
                    (brevecomb_gid, (0, (200, 500)))
                ]
            ),
            (bases, marks)
        );
    }

    fn assert_noexport(source: &str) {
        let result = TestCompile::compile_source(source);

        assert!(!result.contains_glyph("hyphen"));
        let fe_hyphen_consumer = result
            .fe_context
            .glyphs
            .get(&FeWorkIdentifier::Glyph("manual-component".into()));
        assert!(
            !fe_hyphen_consumer
                .default_instance()
                .components
                .iter()
                .any(|c| c.base == "hyphen"),
            "IR glyph should not reference hyphen {fe_hyphen_consumer:?}"
        );
        let be_hyphen_consumer = result
            .be_context
            .glyphs
            .get(&BeWorkIdentifier::GlyfFragment("manual-component".into()).into());
        assert!(
            be_hyphen_consumer.is_simple(),
            "{be_hyphen_consumer:?} should be a simple glyph"
        );
    }

    #[test]
    fn compile_obeys_no_export_glyphs() {
        assert_noexport("glyphs3/WghtVar_NoExport.glyphs");
    }

    #[test]
    fn compile_obeys_no_export_designspace() {
        assert_noexport("designspace_from_glyphs/WghtVar_NoExport.designspace");
    }

    fn gvar_tuple_count(result: &TestCompile, glyph_name: &str) -> usize {
        let font = result.font();
        let gvar = font.gvar().unwrap();
        gvar.glyph_variation_data(result.get_gid(glyph_name).into())
            .unwrap()
            .unwrap()
            .tuples()
            .count()
    }

    /// Number of variation regions used by the given glyph's HVAR advance-width delta set.
    fn hvar_region_count(result: &TestCompile, glyph_name: &str) -> usize {
        let font = result.font();
        let hvar = font.hvar().unwrap();
        let mapping = hvar.advance_width_mapping().unwrap().unwrap();
        let delta_set_index = mapping.get(result.get_gid(glyph_name).to_u32()).unwrap();
        let varstore = hvar.item_variation_store().unwrap();
        let vardata = varstore
            .item_variation_data()
            .get(delta_set_index.outer as usize)
            .unwrap()
            .unwrap();
        vardata.region_indexes().len()
    }

    /// Regression test for <https://github.com/googlefonts/fontc/issues/1840>.
    ///
    /// When a composite references a non-export component AND another component
    /// with a brace (intermediate) layer, flattening the non-export component calls
    /// `ensure_composite_defined_at_component_locations` which adds virtual sources
    /// at the brace layer's location. These extra sources leak into gvar, producing
    /// spurious intermediate tuples on composites that should only have endpoint
    /// master tuples.
    #[test]
    fn non_export_flatten_does_not_leak_brace_layer_sources_into_gvar() {
        let result = TestCompile::compile_source("glyphs3/NonExportWithBraceLayer.glyphs");

        // "A" has a brace layer — it legitimately gets intermediate tuples
        assert_eq!(gvar_tuple_count(&result, "A"), 2);
        // "acutecomb" has no brace layer — just 1 tuple
        assert_eq!(gvar_tuple_count(&result, "acutecomb"), 1);

        // "Aacute" = A + _acutecomb (non-export, composite of acutecomb, NO brace layer).
        // After flattening: A + acutecomb (still purely composite).
        // _acutecomb has no brace layer, so its intermediate is purely interpolated.
        // Should have 1 gvar tuple, not 2 leaked from A's brace.
        assert_eq!(gvar_tuple_count(&result, "Aacute"), 1);

        // HVAR encoding should also be free of leaked brace data: Aacute's
        // advance width variation should use a single peak region, not an
        // intermediate split.
        assert_eq!(hvar_region_count(&result, "Aacute"), 1);
    }

    /// Counterpart to `non_export_flatten_does_not_leak_brace_layer_sources_into_gvar`:
    /// when the non-export component itself HAS a brace layer, the intermediate
    /// tuple must be preserved.
    #[test]
    fn non_export_composite_brace_layer_preserved_in_gvar() {
        let result = TestCompile::compile_source("glyphs3/NonExportWithBraceLayer.glyphs");

        // Agraveacute = A + _graveacute (non-export, composite of gravecomb + acutecomb,
        // WITH a brace layer at wght=700 that non-linearly adjusts acutecomb's offset).
        // After flattening: A + gravecomb + acutecomb (purely composite).
        // Unlike Aacute above, _graveacute's brace layer is its own, so the
        // intermediate is kept — 2 gvar tuples, and HVAR uses the intermediate split.
        assert_eq!(gvar_tuple_count(&result, "Agraveacute"), 2);
        assert_eq!(hvar_region_count(&result, "Agraveacute"), 2);
    }

    /// When non-export flattening produces mixed contours+components, the glyph
    /// gets decomposed by `convert_components_to_contours`, which adds an
    /// intermediate at any remaining component's brace layer. This covers the
    /// end-to-end path that the first test's "non-leak" assertion relies on
    /// indirectly.
    #[test]
    fn non_export_flatten_plus_decompose_adds_brace_intermediate() {
        let result = TestCompile::compile_source("glyphs3/NonExportWithBraceLayer.glyphs");

        // Adot = A + _dot (non-export, simple glyph with contours, NO brace layer).
        // After flattening: contours (from _dot) + component A → mixed content.
        // convert_components_to_contours then decomposes A into contours, adding
        // an intermediate at A's brace layer (wght=700). Result: simple glyph
        // with 2 gvar tuples.
        let font = result.font();
        let gid = result.get_gid("Adot");

        // Adot should be a simple glyph (decomposed)
        let is_long = font.head().unwrap().index_to_loc_format() == 1;
        let glyf = font.glyf().unwrap();
        let loca = font.loca(is_long).unwrap();
        let glyph_data = loca.get_glyf(gid.into(), &glyf).unwrap().unwrap();
        assert!(
            matches!(glyph_data, glyf::Glyph::Simple(_)),
            "Adot should be decomposed to a simple glyph (mixed content + non-export flatten)"
        );

        // And both gvar and HVAR should reflect A's brace layer (wght=700)
        // via the intermediate split.
        assert_eq!(gvar_tuple_count(&result, "Adot"), 2);
        assert_eq!(hvar_region_count(&result, "Adot"), 2);
    }

    #[test]
    fn compile_do_not_decompose_nested_no_export_glyphs() {
        let result = TestCompile::compile("glyphs3/NestedNoExportComponent.glyphs", |mut args| {
            args.flags.set(Flags::FLATTEN_COMPONENTS, true);
            args
        });

        assert!(!result.contains_glyph("_glyph"));
        for name in ["glyph2", "glyph3"] {
            let be_glyph = result
                .be_context
                .glyphs
                .get(&BeWorkIdentifier::GlyfFragment(name.into()).into());
            assert!(
                be_glyph.is_composite(),
                "{be_glyph:?} should be a composite glyph"
            );

            let fe_glyph = result
                .fe_context
                .glyphs
                .get(&FeWorkIdentifier::Glyph(name.into()));
            assert!(
                fe_glyph
                    .default_instance()
                    .components
                    .iter()
                    .all(|c| c.base == "glyph1"),
                "IR glyph should reference glyph1 {fe_glyph:?}"
            );
        }
    }

    fn assert_fs_type(source: &str, expected_fs_type: u16) {
        let compile = TestCompile::compile_source(source);
        let os2 = compile.font().os2().unwrap();

        assert_eq!(expected_fs_type, os2.fs_type());
    }

    #[test]
    fn default_fs_type_glyphs() {
        assert_fs_type("glyphs3/WghtVar.glyphs", 1 << 3);
    }

    #[test]
    fn default_fs_type_designspace() {
        assert_fs_type("wght_var.designspace", 1 << 2);
    }

    #[test]
    fn os2_weight_class_matches_default_wght() {
        let compile = TestCompile::compile_source("glyphs3/WghtVar_3master_CustomOrigin.glyphs");
        let font = compile.font();

        // the default value for 'wght' is 700 (Bold) in this test font
        assert_eq!(vec![(Tag::new(b"wght"), 200.0, 700.0, 700.0)], axes(&font),);
        // ... but the axis is in design units, with no "Axis Location", so Glyphs
        // doesn't read usWeightClass off it: it takes the weightClass of the
        // exporting instance at the default, and there is none, so 400. Glyphs 3.5
        // and 4.1.1 both export exactly that; fontmake would write 700.
        assert_eq!(400, font.os2().unwrap().us_weight_class());
    }

    /// A Glyphs 3 source in design units reads its OS/2 classes off its
    /// instances' weightClass, as Glyphs 3.5 and 4.1.1 export it: the variable
    /// font's off the exporting instance at the default (here the Bold, at 132),
    /// and each static's off its own.
    #[test]
    fn os2_weight_class_from_instances_in_design_units() {
        let source = "glyphs3/WghtVar_Avar_From_Instances.glyphs";
        let compile = TestCompile::compile_source(source);
        let font = compile.font();
        assert_eq!(vec![(Tag::new(b"wght"), 60.0, 132.0, 132.0)], axes(&font));
        assert!(font.avar().is_err(), "no mapping, no avar");
        assert_eq!(700, font.os2().unwrap().us_weight_class());

        for (name, class) in [("Light", 300), ("Regular", 400), ("Medium", 500)] {
            let static_font = compile_instance(source, name);
            assert_eq!(
                class,
                static_font.font().os2().unwrap().us_weight_class(),
                "{name}"
            );
        }
    }

    #[test]
    fn default_master_from_variable_instance_origin() {
        // 'Variable Font Origin' (Bold) is only on the variable font instance
        let compile = TestCompile::compile_source("glyphs3/WghtVar_3master_InstanceOrigin.glyphs");
        let font = compile.font();

        assert_eq!(vec![(Tag::new(b"wght"), 200.0, 700.0, 700.0)], axes(&font),);
        // In design units with no exporting instance at the default, as in
        // os2_weight_class_matches_default_wght: Glyphs 3.5 and 4.1.1 write 400
        assert_eq!(400, font.os2().unwrap().us_weight_class());
    }

    #[test]
    fn os2_width_class_matches_default_wdth_glyphs2() {
        let compile = TestCompile::compile_source("glyphs2/WdthVar.glyphs");
        let font = compile.font();

        // the default value for 'wdth' is 50 (UltraCondensed) in this test font
        assert_eq!(vec![(Tag::new(b"wdth"), 50.0, 50.0, 200.0)], axes(&font),);
        // ... which is reflected in the OS/2 table usWidthClass (UltraCondensed = 1)
        assert_eq!(
            WidthClass::UltraCondensed as u16,
            font.os2().unwrap().us_width_class()
        );
    }

    #[test]
    fn os2_width_class_matches_default_wdth_glyphs3() {
        let compile = TestCompile::compile_source("glyphs3/WdthVar.glyphs");
        let font = compile.font();

        // A Glyphs 3 source without "Axis Location" is user == design, whatever its
        // instances' width classes say, so the axis is the masters' 22-62, as Glyphs
        // 3.5 and 4.1.1 both export it. The default is the UltraCondensed master...
        assert_eq!(vec![(Tag::new(b"wdth"), 22.0, 22.0, 62.0)], axes(&font),);
        // ... which is reflected in the OS/2 table usWidthClass (UltraCondensed = 1),
        // again as Glyphs exports it
        assert_eq!(
            WidthClass::UltraCondensed as u16,
            font.os2().unwrap().us_width_class()
        );
    }

    /// A Glyphs 3 source whose one exporting instance is a Medium with weightClass
    /// 500 at design 483 used to fail with "No default master": glyphsLib's reading
    /// pinned the axis to user 500 and every master fell off it. Glyphs 3.5 and
    /// 4.1.1 export it as a 400-700 axis, no avar, the Medium at 483.
    #[test]
    fn one_exporting_instance_builds_as_glyphs_exports_it() {
        let compile = TestCompile::compile_source("glyphs3/OneExportingInstance.glyphs");
        let font = compile.font();

        assert_eq!(vec![(Tag::new(b"wght"), 400.0, 400.0, 700.0)], axes(&font));
        assert!(font.avar().is_err(), "no mapping, no avar");
        assert_eq!(
            font.fvar()
                .unwrap()
                .instances()
                .unwrap()
                .iter()
                .map(|instance| instance.unwrap().coordinates[0].get().to_f64())
                .collect::<Vec<_>>(),
            vec![483.0]
        );
        // the weightClass is still the Medium's usWeightClass when it's built alone
        let medium = compile_instance("glyphs3/OneExportingInstance.glyphs", "Medium");
        assert_eq!(
            500,
            medium.font().os2().unwrap().us_weight_class(),
            "the class is an OS/2 value"
        );
    }

    #[test]
    fn one_lookup_per_group() {
        let compile = TestCompile::compile_source("glyphs3/Oswald-AE-comb.glyphs");
        let gpos = compile.font().gpos().unwrap();

        // We had a bug where it was 2
        assert_eq!(1, mark_base_lookups(&gpos).len());
    }

    fn assert_post_italic_angle(source: &str, expected_angle: f32) {
        let compile = TestCompile::compile_source(source);
        let post = compile.font().post().unwrap();

        assert_eq!(expected_angle, post.italic_angle().to_f32());
    }

    #[test]
    fn italic_angle_in_glyphs2() {
        assert_post_italic_angle("glyphs2/SlantedFont.glyphs", -12.0);
    }

    #[test]
    fn italic_angle_in_glyphs3() {
        assert_post_italic_angle("glyphs3/SlantedFont.glyphs", -12.0);
    }

    #[test]
    fn italic_angle_in_designspace() {
        assert_post_italic_angle("designspace_from_glyphs/SlantedFont.designspace", -12.0);
    }

    fn assert_hhea_caret_slope(source: &str, expected_slope_rise: i16, expected_slope_run: i16) {
        let compile = TestCompile::compile_source(source);
        let hhea = compile.font().hhea().unwrap();

        assert_eq!(expected_slope_rise, hhea.caret_slope_rise());
        assert_eq!(expected_slope_run, hhea.caret_slope_run());
        assert_eq!(0, hhea.caret_offset());
    }

    #[test]
    fn default_caret_slope_in_glyphs2() {
        assert_hhea_caret_slope("glyphs2/SlantedFont.glyphs", 1000, 213);
    }

    #[test]
    fn default_caret_slope_in_glyphs3() {
        assert_hhea_caret_slope("glyphs3/SlantedFont.glyphs", 1000, 213);
    }

    #[test]
    fn default_caret_slope_in_designspace() {
        assert_hhea_caret_slope("designspace_from_glyphs/SlantedFont.designspace", 1000, 213);
    }

    fn assert_mvar(
        mvar: write_fonts::read::tables::mvar::Mvar,
        expected_value_records: Vec<(Tag, u16)>,
        expected_delta_sets: Vec<Vec<i32>>,
    ) {
        let actual_records = mvar
            .value_records()
            .iter()
            .map(|rec| {
                let rec = rec.unwrap();
                assert_eq!(rec.delta_set_outer_index(), 0);
                (rec.value_tag(), rec.delta_set_inner_index())
            })
            .collect::<Vec<_>>();
        assert_eq!(actual_records, expected_value_records);

        let Some(Ok(varstore)) = mvar.item_variation_store() else {
            panic!("MVAR has no ItemVariationStore?!");
        };

        assert!(!expected_delta_sets.is_empty());
        let expected_num_regions = expected_delta_sets[0].len() as u16;
        assert!(expected_num_regions > 0);
        assert!(
            expected_delta_sets
                .iter()
                .all(|row| row.len() as u16 == expected_num_regions)
        );

        assert_eq!(
            varstore.variation_region_list().unwrap().region_count(),
            expected_num_regions
        );

        assert_eq!(varstore.item_variation_data_count(), 1);
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(
            vardata.region_indexes(),
            (0..expected_num_regions).collect::<Vec<_>>()
        );
        assert_eq!(delta_sets(&vardata), expected_delta_sets);
    }

    #[test]
    fn mvar_from_designspace() {
        // This test font contains 3 masters defined over the 'slnt' axis, the middle
        // one is upright, the other two are slanted backwards and forwards +/-5 degrees.
        // For the sake of simplicity, all variable global metrics in the back-slanted
        // master where offset by -5 units, and in the forward-slanted master by +5 units,
        // so their MVAR records will all point to the same delta set.
        let compile = TestCompile::compile_source("MVAR.designspace");

        assert_mvar(
            compile.font().mvar().unwrap(),
            vec![
                (Tag::new(b"cpht"), 0),
                (Tag::new(b"hasc"), 0),
                (Tag::new(b"hcla"), 0),
                (Tag::new(b"hcld"), 0),
                (Tag::new(b"hcof"), 0),
                (Tag::new(b"hcrn"), 0),
                (Tag::new(b"hcrs"), 0),
                (Tag::new(b"hdsc"), 0),
                (Tag::new(b"hlgp"), 0),
                (Tag::new(b"sbxo"), 0),
                (Tag::new(b"sbxs"), 0),
                (Tag::new(b"sbyo"), 0),
                (Tag::new(b"sbys"), 0),
                (Tag::new(b"spxo"), 0),
                (Tag::new(b"spxs"), 0),
                (Tag::new(b"spyo"), 0),
                (Tag::new(b"spys"), 0),
                (Tag::new(b"stro"), 0),
                (Tag::new(b"strs"), 0),
                (Tag::new(b"undo"), 0),
                (Tag::new(b"unds"), 0),
                (Tag::new(b"xhgt"), 0),
            ],
            vec![vec![5, -5]],
        );
    }

    fn assert_mvar_from_glyphs(mvar: write_fonts::read::tables::mvar::Mvar) {
        // This is almost the same font as MVAR.designspace, with the only difference
        // that the hhea caret slope rise and offset cannot be tested because Glyphs.app
        // has no custom parameters for them; only the hhea caret slope run 'hcrn' can
        // be indirectly tweaked via the italic angle.
        assert_mvar(
            mvar,
            vec![
                (Tag::new(b"cpht"), 0),
                (Tag::new(b"hasc"), 0),
                (Tag::new(b"hcla"), 0),
                (Tag::new(b"hcld"), 0),
                // (Tag::new(b"hcof"), ?),
                // (Tag::new(b"hcrs"), ?),
                (Tag::new(b"hcrn"), 1),
                (Tag::new(b"hdsc"), 0),
                (Tag::new(b"hlgp"), 0),
                (Tag::new(b"sbxo"), 0),
                (Tag::new(b"sbxs"), 0),
                (Tag::new(b"sbyo"), 0),
                (Tag::new(b"sbys"), 0),
                (Tag::new(b"spxo"), 0),
                (Tag::new(b"spxs"), 0),
                (Tag::new(b"spyo"), 0),
                (Tag::new(b"spys"), 0),
                (Tag::new(b"stro"), 0),
                (Tag::new(b"strs"), 0),
                (Tag::new(b"undo"), 0),
                (Tag::new(b"unds"), 0),
                (Tag::new(b"xhgt"), 0),
            ],
            vec![
                vec![5, -5],   // deltas for everything except 'hcrn'
                vec![87, -87], // 'hcrn' deltas, derived from the italic angle
            ],
        );
    }

    #[test]
    fn mvar_from_glyphs2() {
        let compile = TestCompile::compile_source("glyphs2/MVAR.glyphs");
        assert_mvar_from_glyphs(compile.font().mvar().unwrap());
    }

    #[test]
    fn mvar_from_glyphs3() {
        let compile = TestCompile::compile_source("glyphs3/MVAR.glyphs");
        assert_mvar_from_glyphs(compile.font().mvar().unwrap());
    }

    #[test]
    fn strikeout_size_fallback() {
        let compile =
            TestCompile::compile_source("glyphs3/GlobalMetrics_font_customParameters.glyphs");

        let strikeout_variation = compile
            .fe_context
            .global_metrics
            .get()
            .deltas(GlobalMetric::StrikeoutSize)
            .clone();

        let mut light = VariationRegion::default();
        light.insert(Tag::new(b"wght"), Tent::zeroes());

        let mut elsewhere = VariationRegion::default();
        elsewhere.insert(
            Tag::new(b"wght"),
            Tent::new(
                NormalizedCoord::new(0),
                NormalizedCoord::MAX,
                NormalizedCoord::MAX,
            ),
        );

        // Light has an explicit 40, everything else uses 42.
        assert_eq!(strikeout_variation.len(), 2);
        assert_eq!(
            strikeout_variation
                .iter()
                .find_map(|(region, deltas)| (*region == light).then_some(deltas)),
            Some(&vec![40.0])
        );
        assert_eq!(
            strikeout_variation
                .iter()
                .find_map(|(region, deltas)| (*region == elsewhere).then_some(deltas)),
            Some(&vec![2.0])
        );
    }

    #[test]
    fn compile_ufo() {
        let result = TestCompile::compile_source("WghtVar-Bold.ufo");
        let font = result.font();
        let name = font.name().unwrap();

        // Expected values based on
        //  fontmake resources/testdata/WghtVar-Bold.ufo
        //  ttx -o - -t name master_ttf/WghtVar-Bold.ttf
        assert_eq!(
            vec![
                (NameId::FAMILY_NAME, "Wght Var".to_string()),
                (NameId::SUBFAMILY_NAME, "Regular".to_string()),
                (NameId::UNIQUE_ID, "0.000;    ;WghtVar-Regular".to_string()),
                (NameId::FULL_NAME, "Wght Var Regular".to_string()),
                (NameId::VERSION_STRING, "Version 0.000".to_string()),
                (NameId::POSTSCRIPT_NAME, "WghtVar-Regular".to_string()),
            ],
            name.name_record()
                .iter()
                .map(|nr| (nr.name_id.get(), resolve_name(&name, nr.name_id()).unwrap()))
                .collect::<Vec<_>>()
        );
    }

    /// Variation regions reach the end of the axis, not the outermost master.
    ///
    /// The test font's wght axis runs 400..900 but its heaviest master is at 700, so
    /// nothing sits at normalized 1.0; masters land at 0, 0.4 (a sparse brace layer)
    /// and 0.6. We used to stop each region at the outermost master, which cut variation
    /// off entirely past wght 700: <https://github.com/googlefonts/fontc/issues/2012>
    #[test]
    fn variation_regions_reach_end_of_axis() {
        let result = TestCompile::compile_source("wght_var_wide_axis.designspace");
        let font = result.font();
        let gvar = font.gvar().unwrap();

        let var_data = gvar
            .glyph_variation_data(result.get_gid("bar").into())
            .unwrap()
            .expect("'bar' varies at every master");

        // an absent intermediate region means the implied one, per
        // https://learn.microsoft.com/en-us/typography/opentype/spec/otvarcommonformats#tuple-variation-store-header
        let regions = var_data
            .tuples()
            .map(|tuple| {
                let peak = tuple.peak().get(0).unwrap();
                let start = tuple
                    .intermediate_start()
                    .map(|t| t.get(0).unwrap())
                    .unwrap_or_else(|| peak.min(F2Dot14::ZERO));
                let end = tuple
                    .intermediate_end()
                    .map(|t| t.get(0).unwrap())
                    .unwrap_or_else(|| peak.max(F2Dot14::ZERO));
                (start, peak, end)
            })
            .collect::<Vec<_>>();

        let f2dot14 = |v| F2Dot14::from_f32(v);
        assert_eq!(
            vec![
                (f2dot14(0.0), f2dot14(0.4), f2dot14(1.0)),
                (f2dot14(0.4), f2dot14(0.6), f2dot14(1.0)),
            ],
            regions
        );
    }

    #[test]
    fn compile_empty_gvar_with_correct_axis_count() {
        // The test font contains a 'wght' axis and only 1 UFO source with a variable
        // FEA that varies the position of glyph 'A' based on the wght axis; the gvar
        // actually contains no glyph variations. Taken from
        // https://github.com/googlefonts/fontc/issues/815
        let result = TestCompile::compile_source("varpos.designspace");
        let font = result.font();

        let fvar = font.fvar().unwrap();
        let gvar = font.gvar().unwrap();

        // We assert that axis_count matches fvar's despite the gvar being no-op
        // (i.e. all glyph variations are empty)
        assert_eq!(fvar.axis_count(), 1);
        assert_eq!(fvar.axis_count(), gvar.axis_count());
        let glyph_count = font.maxp().unwrap().num_glyphs();
        assert_eq!(gvar.glyph_count(), glyph_count);
        assert!((0..glyph_count).all(|gid| {
            gvar.glyph_variation_data(GlyphId16::new(gid).into())
                .unwrap()
                .is_none()
        }));
    }

    // if a font has custom gdef categories defined, create the gdef table and
    // with the appropriate GlyphClassDef subtable, even if there's no GPOS/GSUB
    // or no other stuff in GDEF (... to match fontmake, see
    // <https://github.com/googlefonts/fontmake/issues/1120>)
    #[test]
    fn gdef_glyph_categories_without_any_layout() {
        let compile = TestCompile::compile_source("glyphs3/gdef_categories_no_layout.glyphs");
        let font = compile.font();
        let gdef = font.gdef().unwrap();
        let classdef = gdef.glyph_class_def().unwrap().unwrap();
        assert_eq!(classdef.iter().count(), 1)
    }

    // when gdef categories exist but the glyphs are all non-exported (absent from glyph order),
    // no GlyphClassDef (and thus no GDEF table) should be created.
    // https://github.com/googlefonts/fontc/issues/XXXX
    #[test]
    fn no_gdef_when_mark_glyphs_are_non_exported() {
        let compile =
            TestCompile::compile_source("glyphs3/gdef_categories_non_exported_mark.glyphs");
        let font = compile.font();
        // the only mark glyph has export=0, so it is absent from the glyph order.
        // this means no GlyphClassDef should be set, and no GDEF table should exist.
        assert!(
            font.gdef().is_err(),
            "expected no GDEF when all mark glyphs are non-exported"
        );
    }

    // <https://github.com/googlefonts/fontc/issues/1008>
    #[test]
    fn no_names_for_instances_in_a_static_font() {
        let compile = TestCompile::compile_source("glyphs3/StaticWithInstance.glyphs");
        let font = compile.font();

        // <https://learn.microsoft.com/en-us/typography/opentype/spec/name#name-ids>
        let name = font.name().unwrap();
        let font_specific_names = name
            .name_record()
            .iter()
            .filter_map(|nr| {
                if nr.name_id().to_u16() > 255 {
                    Some((nr.name_id(), nr.string(name.string_data()).unwrap()))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        assert!(
            font_specific_names.is_empty(),
            "Should have no font specific names, got {font_specific_names:?}"
        );
    }

    // <https://github.com/googlefonts/fontc/issues/1022>
    // We used to mistakenly only count repeat use of the same component once
    #[test]
    fn duplicate_components_count_in_maxp() {
        let compile = TestCompile::compile_source("glyphs3/PixelRef.glyphs");
        let font = compile.font();
        let maxp = font.maxp().unwrap();
        // 3 uses of the "pixel" component which has 4 points
        assert_eq!(
            (12, 3),
            (
                maxp.max_composite_points().unwrap(),
                maxp.max_composite_contours().unwrap()
            )
        );
    }

    fn assert_expected_unicode_ranges(source: &str) {
        let compile = TestCompile::compile_source(source);
        let font = compile.font();
        let os2 = font.os2().unwrap();

        assert_eq!(
            [1 | (1 << 28), (1 << 20) | (1 << 24), 0, 1 << 26],
            [
                os2.ul_unicode_range_1(),
                os2.ul_unicode_range_2(),
                os2.ul_unicode_range_3(),
                os2.ul_unicode_range_4()
            ]
        );
    }

    #[test]
    fn obeys_source_unicode_ranges_glyphs() {
        assert_expected_unicode_ranges("glyphs3/WghtVar_OS2.glyphs");
    }

    #[test]
    fn obeys_source_unicode_ranges_designspace() {
        assert_expected_unicode_ranges("designspace_from_glyphs/WghtVarOS2.designspace");
    }

    fn assert_expected_codepage_ranges(source: &str) {
        let compile = TestCompile::compile_source(source);
        let font = compile.font();
        let os2 = font.os2().unwrap();

        assert_eq!(
            [Some(1 | (1 << 1) | (1 << 19)), Some(1 << 31)],
            [os2.ul_code_page_range_1(), os2.ul_code_page_range_2(),]
        );
    }

    #[test]
    fn obeys_source_codepage_ranges_glyphs() {
        assert_expected_codepage_ranges("glyphs3/WghtVar_OS2.glyphs");
    }

    #[test]
    fn obeys_source_codepage_ranges_designspace() {
        assert_expected_codepage_ranges("designspace_from_glyphs/WghtVarOS2.designspace");
    }

    #[test]
    fn bbox_of_nested_components() {
        let compile = TestCompile::compile_source("glyphs2/MatrixComponent.glyphs");
        let font = compile.font();
        let glyf = font.glyf().unwrap();
        let loca = font.loca(false).unwrap();

        // original glyph and transformed derivatives sketched in https://codepen.io/rs42/pen/wvVqVPL?editors=1000
        // "correct" values taken from fontmake compilation

        let expected_rot30_bbox = Rect::new(75.0, 107.0, 359.0, 300.0);
        let expected_rot60more_bbox = Rect::new(50.0, 149.0, 150.0, 449.0);

        let gids = ["rot30", "rot60more"]
            .into_iter()
            .map(|gn| {
                compile
                    .fe_context
                    .glyph_order
                    .get()
                    .glyph_id(gn)
                    .map(|gid16| GlyphId::new(gid16.to_u32()))
                    .unwrap()
            })
            .collect::<Vec<_>>();

        let boxes = gids
            .iter()
            .map(|gid| loca.get_glyf(*gid, &glyf).unwrap().unwrap())
            .map(|glyf| {
                Rect::new(
                    glyf.x_min() as f64,
                    glyf.y_min() as f64,
                    glyf.x_max() as f64,
                    glyf.y_max() as f64,
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(vec![expected_rot30_bbox, expected_rot60more_bbox], boxes);
    }

    #[test]
    fn mostly_unique_names() {
        let compile = TestCompile::compile_source("glyphs3/DuplicateNames.glyphs");
        let font = compile.font();
        let name = font.name().unwrap();
        let fvar = font.fvar().unwrap();
        let stat = font.stat().unwrap();

        let axes = fvar.axes().unwrap().iter().collect::<Vec<_>>();
        let default_location = axes.iter().map(|a| a.default_value()).collect::<Vec<_>>();
        let named_instances = fvar
            .instances()
            .unwrap()
            .iter()
            .map(|ni| ni.unwrap())
            .collect::<Vec<_>>();

        // Default instance's subfamily name matches subfamily (nameID=2); it can/should share
        let default_instance_name_id = named_instances
            .iter()
            .find_map(|ni| (ni.coordinates == default_location).then_some(ni.subfamily_name_id))
            .unwrap();

        assert_eq!(NameId::SUBFAMILY_NAME, default_instance_name_id);
        assert_eq!(
            "Regular".to_string(),
            resolve_name(&name, default_instance_name_id).unwrap()
        );

        // Non-default instance's subfamily name is only allowed to reuse names from
        // the font-specific nameID range >= 256
        let min_font_specific_name_id = NameId::new(256);
        let non_default_instance_name_id = named_instances
            .iter()
            .find_map(|ni| (ni.coordinates != default_location).then_some(ni.subfamily_name_id))
            .unwrap();

        assert!(non_default_instance_name_id >= min_font_specific_name_id);
        assert_eq!(
            "Bold".to_string(),
            resolve_name(&name, non_default_instance_name_id).unwrap()
        );

        // Similarly fvar/STAT axis names aren't allowed to share spec-reserved nameIDs
        // (despite this particular axis was artificially named "Regular" to show this)
        let axis_name_id = axes.first().map(|a| a.axis_name_id()).unwrap();

        assert!(axis_name_id >= min_font_specific_name_id);
        assert_eq!(
            "Regular".to_string(),
            resolve_name(&name, axis_name_id).unwrap()
        );

        let design_axis_name_id = stat
            .design_axes()
            .unwrap()
            .first()
            .map(|a| a.axis_name_id())
            .unwrap();

        assert_eq!(design_axis_name_id, axis_name_id);
    }

    #[test]
    fn allow_duplicate_components() {
        // This used to crash us, <https://github.com/googlefonts/fontc/issues/1115>
        TestCompile::compile_source("DoubleComponentError/OuterInner.designspace");
    }

    #[test]
    fn merge_stylistic_set_names() {
        let result = TestCompile::compile_source("glyphs3/WghtVarWithStylisticSet.glyphs");
        let font = result.font();
        let name = font.name().unwrap();

        let names = name
            .name_record()
            .iter()
            .map(|rec| {
                let value = rec.string(name.string_data()).unwrap().to_string();
                (
                    rec.name_id(),
                    rec.language_id(),
                    strip_fontc_version_tag(&value).to_string(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                (NameId::COPYRIGHT_NOTICE, 0x0409, "Copy!".to_owned()),
                (NameId::FAMILY_NAME, 0x0409, "WghtVar".to_owned()),
                (NameId::SUBFAMILY_NAME, 0x0409, "Regular".to_owned()),
                (
                    NameId::UNIQUE_ID,
                    0x0409,
                    "1.234;    ;WghtVar-Regular".to_owned()
                ),
                (NameId::FULL_NAME, 0x0409, "WghtVar Regular".to_owned()),
                (NameId::VERSION_STRING, 0x0409, "Version 1.234".to_owned()),
                (
                    NameId::POSTSCRIPT_NAME,
                    0x0409,
                    "WghtVar-Regular".to_owned()
                ),
                (
                    NameId::DESCRIPTION,
                    0x0409,
                    "The greatest weight var".to_owned()
                ),
                (
                    NameId::LICENSE_URL,
                    0x0409,
                    "https://example.com/my/font/license".to_owned()
                ),
                (NameId::new(256), 0x0409, "Weight".to_owned()),
                (NameId::new(257), 0x0409, "my fun feature".to_owned()),
                (NameId::FAMILY_NAME, 0x0C0A, "SpanishWghtVar".to_owned()),
                (
                    NameId::DESCRIPTION,
                    0x0C0A,
                    "El mayor peso variable".to_owned()
                ),
            ]
        );

        let gsub = font.gsub().unwrap();
        let feature_list = gsub.feature_list().unwrap();
        assert_eq!(feature_list.feature_records().len(), 2);
        let feature = feature_list.feature_records()[0]
            .feature(feature_list.offset_data())
            .unwrap();
        let params = feature.feature_params().unwrap().unwrap();
        let FeatureParams::StylisticSet(params) = params else {
            panic!("wrong feature params type");
        };

        // matches what is in the name table
        assert_eq!(params.ui_name_id().to_u16(), 257);
    }

    #[test]
    fn skip_empty_stylistic_set_names() {
        let result = TestCompile::compile_source("glyphs3/WghtVarWithStylisticSet.glyphs");
        let font = result.font();
        let gsub = font.gsub().unwrap();
        let feature_list = gsub.feature_list().unwrap();
        assert_eq!(feature_list.feature_records().len(), 2);
        let ss02 = feature_list.feature_records()[1]
            .feature(feature_list.offset_data())
            .unwrap();
        assert!(ss02.feature_params().is_none());
    }

    // A Glyphs.app glyph predicate token selects glyphs by their attributes,
    // so it needs `category`/`case`/`unicode` threaded all the way from
    // glyphs-reader to fea-rs. The fixture's class is
    //     $[category like "Letter" && case == lower && unicode != nil]
    // which Glyphs.app expands to `a`: `A` is upper, `one` is a Number, `space`
    // is a Separator, and `a.alt` has no codepoint. (glyphsLib reads the bare
    // `nil` as the string "nil", which makes that clause true of every glyph,
    // so to fontmake the class is `a a.alt`.)
    #[test]
    fn glyph_predicate_class_from_source_attributes() {
        let result = TestCompile::compile_source("glyphs3/GlyphPredicateClass.glyphs");
        assert_eq!(predicate_coverages(&result), vec!["ss01: a"]);
    }

    // Where a glyph stores no category, subCategory or case, a predicate
    // compares the value Glyphs.app derives from its glyph data and the glyph
    // name, and a stored value (even `noCase`) wins. Glyphs 3.5 and 4.1.1
    // exports of the same glyphs agree on every one of these. Every glyph
    // has a case, `noCase` when nothing gives it one, which `ss06` compares
    // with the bare constant.
    #[test]
    fn glyph_predicate_class_from_derived_attributes() {
        let result = TestCompile::compile_source("glyphs3/GlyphPredicateDerived.glyphs");
        assert_eq!(
            predicate_coverages(&result),
            vec![
                "ss01: A A.alt",
                "ss02: a one.osf",
                "ss03: a.sc",
                "ss04: A A.alt a a.sc b",
                "ss05: one one.osf",
                "ss06: space b c one period",
            ]
        );
    }

    /// Each feature's single-substitution coverage, as "tag: glyph glyph...",
    /// in GID order.
    fn predicate_coverages(result: &TestCompile) -> Vec<String> {
        let font = result.font();
        let gsub = font.gsub().unwrap();
        let lookups = gsub.lookup_list().unwrap();
        let features = gsub.feature_list().unwrap();
        features
            .feature_records()
            .iter()
            .map(|record| {
                let feature = record.feature(features.offset_data()).unwrap();
                let mut gids = Vec::new();
                for index in feature.lookup_list_indices() {
                    let SubstitutionLookup::Single(lookup) =
                        lookups.lookups().get(index.get() as usize).unwrap()
                    else {
                        panic!("expected a single substitution lookup");
                    };
                    for subtable in lookup.subtables().iter() {
                        let coverage = match subtable.unwrap() {
                            SingleSubst::Format1(sub) => sub.coverage().unwrap(),
                            SingleSubst::Format2(sub) => sub.coverage().unwrap(),
                            _ => panic!("unexpected single substitution format"),
                        };
                        gids.extend(coverage.iter());
                    }
                }
                gids.sort();
                let glyphs: Vec<_> = gids
                    .into_iter()
                    .map(|gid| {
                        let gid = GlyphId16::new(gid.to_u32() as u16);
                        result.get_glyph_name(gid).unwrap().to_string()
                    })
                    .collect();
                format!("{}: {}", record.feature_tag(), glyphs.join(" "))
            })
            .collect()
    }

    #[test]
    fn merge_name_table_from_fea() {
        let result = TestCompile::compile_source("CustomNameTableInFea.ufo");
        let font = result.font();
        let name = font.name().unwrap();

        let names = name
            .name_record()
            .iter()
            .map(|rec| (rec.name_id(), resolve_name(&name, rec.name_id()).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                (NameId::FAMILY_NAME, "Wght Var".to_string()),
                (NameId::SUBFAMILY_NAME, "Regular".to_string()),
                (NameId::UNIQUE_ID, "0.000;    ;WghtVar-Regular".to_string()),
                (NameId::FULL_NAME, "set from FEA name table".to_string()),
                (NameId::VERSION_STRING, "Version 0.000".to_string()),
                (NameId::POSTSCRIPT_NAME, "WghtVar-Regular".to_string()),
                (NameId::DESIGNER, "Joachim Müller-Lancé".to_string()),
            ]
        );
    }

    #[test]
    fn remap_nameids_for_gpos_featureparam() {
        let result = TestCompile::compile_source("glyphs3/GposWithFeatureParamName.glyphs");
        let font = result.font();
        let gpos = font.gpos().unwrap();
        let name = font.name().unwrap();
        let features = gpos.feature_list().unwrap();
        assert_eq!(features.feature_count(), 1);
        let feat = features
            .feature_records()
            .first()
            .unwrap()
            .feature(features.offset_data())
            .unwrap();
        let FeatureParams::StylisticSet(params) = feat.feature_params().unwrap().unwrap() else {
            panic!("not a stylistic set");
        };

        let name_id = params.ui_name_id();

        let matching_ids = name
            .name_record()
            .iter()
            .filter(|rec| rec.name_id() == name_id)
            .collect::<Vec<_>>();
        assert_eq!(matching_ids.len(), 1);

        let name = matching_ids[0].string(name.string_data()).unwrap();
        assert_eq!(name.to_string(), "An extremely stylish set");
    }

    #[test]
    fn use_base_table_from_fea() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let result = TestCompile::compile_source("CustomBaseTableInFea.ufo");
        let font = result.font();
        let base = font.base().unwrap();
        let horiz = base.horiz_axis().unwrap().unwrap();
        let horiz_tags = horiz.base_tag_list().unwrap().unwrap().baseline_tags();
        assert_eq!(horiz_tags, [Tag::new(b"ideo")]);
        let horiz_scripts = horiz.base_script_list().unwrap();
        assert_eq!(horiz_scripts.base_script_count(), 1);

        let vert = base.vert_axis().unwrap().unwrap();
        let vert_tags = vert.base_tag_list().unwrap().unwrap().baseline_tags();
        assert_eq!(vert_tags, [Tag::new(b"romn")]);
        let vert_scripts = vert.base_script_list().unwrap();
        assert_eq!(vert_scripts.base_script_count(), 2);
    }

    #[test]
    fn use_stat_table_from_fea() {
        let result = TestCompile::compile_source("CustomStatInFea.ufo");
        let font = result.font();
        let name = font.name().unwrap();

        let names = name
            .name_record()
            .iter()
            .map(|rec| (rec.name_id(), resolve_name(&name, rec.name_id()).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                (NameId::FAMILY_NAME, "New Font".to_string()),
                (NameId::SUBFAMILY_NAME, "Regular".to_string()),
                (NameId::UNIQUE_ID, "0.000;    ;NewFont-Regular".to_string()),
                (NameId::FULL_NAME, "New Font Regular".to_string()),
                (NameId::VERSION_STRING, "Version 0.000".to_string()),
                (NameId::POSTSCRIPT_NAME, "NewFont-Regular".to_string()),
                // these names come from STAT
                (NameId::new(256), "Regular".to_string()),
                (NameId::new(257), "Italic".to_string()),
                (NameId::new(258), "Upright".to_string()),
                (NameId::new(259), "Italic".to_string()),
            ]
        );

        let stat = font.stat().unwrap();
        let design_axes = stat.design_axes().unwrap();
        assert_eq!(
            design_axes
                .iter()
                .map(|axis| axis.axis_tag())
                .collect::<Vec<_>>(),
            [Tag::new(b"ital")]
        );

        let axis_values = stat.offset_to_axis_values().unwrap().unwrap();
        assert_eq!(axis_values.axis_values().len(), 2);
    }

    #[test]
    fn generate_meta_table() {
        let result = TestCompile::compile_source("glyphs3/MetaTable.glyphs");
        let meta = result.be_context.meta.get();
        assert_eq!(
            meta.data_maps,
            [
                DataMapRecord::new(
                    Tag::new(b"dlng"),
                    Metadata::ScriptLangTags(vec![ScriptLangTag::new("latn-en".into()).unwrap()]),
                ),
                DataMapRecord::new(
                    Tag::new(b"slng"),
                    Metadata::ScriptLangTags(vec![
                        ScriptLangTag::new("latn".into()).unwrap(),
                        ScriptLangTag::new("derp".into()).unwrap()
                    ]),
                )
            ]
        );
    }

    #[test]
    fn generate_meta_table_trims_scriptlangtags() {
        // glyphsLib splits on ',' and strips whitespace; fontc must match, or a
        // source like Agbalumo's "Latn, Am, Tig, Tir, sgw" compiles differently
        // from fontmake.
        let result = TestCompile::compile_source("glyphs3/MetaTableSpacedTags.glyphs");
        let meta = result.be_context.meta.get();
        let expected =
            ["Latn", "Am", "Tig", "Tir", "sgw"].map(|tag| ScriptLangTag::new(tag.into()).unwrap());
        assert_eq!(
            meta.data_maps,
            [
                DataMapRecord::new(
                    Tag::new(b"dlng"),
                    Metadata::ScriptLangTags(expected.to_vec())
                ),
                DataMapRecord::new(
                    Tag::new(b"slng"),
                    Metadata::ScriptLangTags(expected.to_vec())
                )
            ]
        );
    }

    #[test]
    fn dont_generate_meta_table_if_no_glyphs_param() {
        let result = TestCompile::compile_source("glyphs3/NoMetaTable.glyphs");
        assert!(result.be_context.meta.try_get().is_none())
    }

    #[test]
    fn dont_generate_meta_table_if_empty_glyphs_param() {
        let result = TestCompile::compile_source("glyphs3/EmptyMetaTable.glyphs");
        assert!(result.be_context.meta.try_get().is_none())
    }

    #[test]
    fn cpal_solid() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-solid.glyphs");
        let cpal = result.font().cpal().unwrap();
        assert_eq!(
            (
                1,
                2,
                [
                    ColorRecord {
                        red: 177,
                        green: 216,
                        blue: 243,
                        alpha: 255
                    },
                    ColorRecord {
                        red: 42,
                        green: 43,
                        blue: 44,
                        alpha: 255
                    },
                ]
                .as_slice()
            ),
            (
                cpal.num_palettes(),
                cpal.num_palette_entries(),
                cpal.color_records_array().unwrap().unwrap()
            )
        );
    }

    #[test]
    fn cpal_prefer_master() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-palette-redefinition.glyphs");
        let cpal = result.font().cpal().unwrap();
        assert_eq!(
            (
                2,
                2,
                [
                    ColorRecord {
                        red: 20,
                        green: 21,
                        blue: 22,
                        alpha: 23
                    },
                    ColorRecord {
                        red: 24,
                        green: 25,
                        blue: 26,
                        alpha: 27
                    },
                    ColorRecord {
                        red: 28,
                        green: 29,
                        blue: 30,
                        alpha: 31
                    },
                    ColorRecord {
                        red: 32,
                        green: 33,
                        blue: 34,
                        alpha: 35
                    },
                ]
                .as_slice()
            ),
            (
                cpal.num_palettes(),
                cpal.num_palette_entries(),
                cpal.color_records_array().unwrap().unwrap()
            )
        );
    }

    #[test]
    fn cpal_grayscale() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-grayscale.glyphs");
        let cpal = result.font().cpal().unwrap();
        assert_eq!(
            (
                1,
                2,
                [
                    ColorRecord {
                        red: 64,
                        green: 64,
                        blue: 64,
                        alpha: 255
                    },
                    ColorRecord {
                        red: 0,
                        green: 0,
                        blue: 0,
                        alpha: 255
                    },
                ]
                .as_slice()
            ),
            (
                cpal.num_palettes(),
                cpal.num_palette_entries(),
                cpal.color_records_array().unwrap().unwrap()
            )
        );
    }

    #[test]
    fn cpal_gradients() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-gradient.glyphs");
        let cpal = result.font().cpal().unwrap();
        assert_eq!(
            (
                1,
                2,
                [
                    ColorRecord {
                        red: 255,
                        green: 0,
                        blue: 0,
                        alpha: 255
                    },
                    ColorRecord {
                        red: 0,
                        green: 0,
                        blue: 255,
                        alpha: 255
                    }
                ]
                .as_slice()
            ),
            (
                cpal.num_palettes(),
                cpal.num_palette_entries(),
                cpal.color_records_array().unwrap().unwrap()
            )
        );
    }

    #[test]
    fn cpal_from_declared_palettes() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-1layer.glyphs");
        let cpal = result.font().cpal().unwrap();
        assert_eq!(
            (
                2,
                2,
                [
                    ColorRecord {
                        red: 1,
                        green: 2,
                        blue: 3,
                        alpha: 4
                    },
                    ColorRecord {
                        red: 5,
                        green: 6,
                        blue: 7,
                        alpha: 8
                    },
                    ColorRecord {
                        red: 9,
                        green: 10,
                        blue: 11,
                        alpha: 12
                    },
                    ColorRecord {
                        red: 13,
                        green: 14,
                        blue: 15,
                        alpha: 16
                    },
                ]
                .as_slice()
            ),
            (
                cpal.num_palettes(),
                cpal.num_palette_entries(),
                cpal.color_records_array().unwrap().unwrap()
            )
        );
    }

    #[test]
    fn color_me_not() {
        let compile = TestCompile::compile_source("glyphs3/WghtVar.glyphs");
        assert!(compile.font().cpal().is_err());
        assert!(compile.font().colr().is_err());
    }

    #[test]
    fn color_only_if_explicitly_color() {
        let compile = TestCompile::compile_source("glyphs3/COLRv1-solidnoncolor.glyphs");
        assert!(compile.font().cpal().is_err());
        assert!(compile.font().colr().is_err());
    }

    #[test]
    fn colr_grayscale() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-grayscale.glyphs");
        result.font().colr().unwrap(); // for now just check the table exists
    }

    #[test]
    fn colrv0_sorted_structures() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-reordered.glyphs");
        let colr = result.font().colr().unwrap();

        for pair in colr.base_glyph_records().unwrap().unwrap().windows(2) {
            assert!(
                pair[0].glyph_id().to_u32() < pair[1].glyph_id().to_u32(),
                "Not sorted: {pair:#?}"
            );
        }
    }

    #[test]
    fn colrv1_sorted_structures() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-reordered.glyphs");
        let colr = result.font().colr().unwrap();

        for pair in colr
            .base_glyph_list()
            .unwrap()
            .unwrap()
            .base_glyph_paint_records()
            .windows(2)
        {
            assert!(
                pair[0].glyph_id().to_u32() < pair[1].glyph_id().to_u32(),
                "Not sorted: {pair:#?}"
            );
        }

        let clips = colr.clip_list().unwrap().unwrap().clips();
        for clip in clips {
            assert!(
                clip.start_glyph_id().to_u32() <= clip.end_glyph_id().to_u32(),
                "Bad start/end: {clip:#?}"
            );
        }
        for pair in clips.windows(2) {
            assert!(
                pair[0].end_glyph_id() < pair[1].start_glyph_id(),
                "Not sorted: {pair:#?}"
            );
        }
    }

    fn root_paint<'a>(compile: &TestCompile, colr: &Colr<'a>, glyph_name: &str) -> Paint<'a> {
        let gid = compile.get_gid(glyph_name);
        let base_glyph_list = colr.base_glyph_list().unwrap().unwrap();
        let base_glyphs = base_glyph_list.base_glyph_paint_records();
        let base_glyph = base_glyphs.iter().find(|bg| bg.glyph_id() == gid).unwrap();

        base_glyph
            .paint(base_glyph_list.offset_data())
            .expect("A valid paint")
    }

    fn root_paint_glyph<'a>(
        compile: &TestCompile,
        colr: &Colr<'a>,
        glyph_name: &str,
    ) -> PaintGlyph<'a> {
        let paint = root_paint(compile, colr, glyph_name);
        let Paint::Glyph(paint) = paint else {
            panic!("Expected a PaintGlyph for {glyph_name}");
        };
        paint
    }

    /// The paints under `paint` in drawing order, expanding PaintColrLayers slices.
    fn layer_leaves<'a>(colr: &Colr<'a>, paint: Paint<'a>) -> Vec<Paint<'a>> {
        let Paint::ColrLayers(paint) = paint else {
            return vec![paint];
        };
        let layer_list = colr.layer_list().unwrap().unwrap();
        (paint.first_layer_index()..paint.first_layer_index() + u32::from(paint.num_layers()))
            .flat_map(|i| layer_leaves(colr, layer_list.paints().get(i as usize).unwrap()))
            .collect()
    }

    fn color_glyph_id(paint: Paint) -> GlyphId16 {
        match paint {
            Paint::ColrGlyph(reference) => reference.glyph_id(),
            _ => panic!("Expected a color glyph reference"),
        }
    }

    /// (offset, palette index, alpha) of each stop.
    fn color_stops(line: &write_fonts::read::tables::colr::ColorLine) -> Vec<(f32, u16, f32)> {
        line.color_stops()
            .iter()
            .map(|s| {
                (
                    s.stop_offset().to_f32(),
                    s.palette_index(),
                    s.alpha().to_f32(),
                )
            })
            .collect()
    }

    /// Static clip boxes by glyph id, one entry per glyph in each record's range.
    fn clip_boxes(colr: &Colr) -> BTreeMap<GlyphId16, (i16, i16, i16, i16)> {
        use write_fonts::read::tables::colr::ClipBox;

        let mut result = BTreeMap::new();
        let Some(clips) = colr.clip_list().map(|c| c.unwrap()) else {
            return result;
        };
        for record in clips.clips() {
            let ClipBox::Format1(clip) = record.clip_box(clips.offset_data()).unwrap() else {
                panic!("Expected a static clip box");
            };
            let bounds = (
                clip.x_min().to_i16(),
                clip.y_min().to_i16(),
                clip.x_max().to_i16(),
                clip.y_max().to_i16(),
            );
            for gid in record.start_glyph_id().to_u16()..=record.end_glyph_id().to_u16() {
                result.insert(GlyphId16::new(gid), bounds);
            }
        }
        result
    }

    #[test]
    fn colr_gradient_linear() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-grayscale.glyphs");
        let colr = result.font().colr().expect("COLR");

        // Glyph A has bbox (63, 0) to (542, 500) -> width=479, height=500
        // Gradient p0=(0.1, 0.1), p1=(0.9, 0.9) in percentage coordinates
        // Expected absolute coordinates:
        //   p0: (63 + 479*0.1, 0 + 500*0.1) = (111, 50)
        //   p1: (63 + 479*0.9, 0 + 500*0.9) = (494, 450)
        //   p2: perpendicular rotation in absolute space = (511, -333)
        let Paint::LinearGradient(grad) = root_paint_glyph(&result, &colr, "A")
            .paint()
            .expect("Valid paint")
        else {
            panic!("Expected LinearGradient");
        };

        let coords = (
            (grad.x0().to_i16(), grad.y0().to_i16()),
            (grad.x1().to_i16(), grad.y1().to_i16()),
            (grad.x2().to_i16(), grad.y2().to_i16()),
        );
        assert_eq!(coords, ((111, 50), (494, 450), (511, -333)), "p0, p1, p2");
    }

    #[test]
    fn colr_gradient_radial() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-gradient.glyphs");
        let colr = result.font().colr().expect("COLR");

        // Glyph K has bbox (63, 0) to (542, 500) -> width=479, height=500
        // Radial gradient with center=(0.5, 0.5) in percentage coordinates
        // Expected absolute coordinates:
        //   p0 = p1: (63 + 479*0.5, 0 + 500*0.5) = (303, 250)
        //   r0: 0 (default)
        //   r1: max distance from center to corners = 346
        //     Center in bbox-relative coords: (239.5, 250)
        //     Distance to all corners (0,0), (479,0), (0,500), (479,500): ~346
        let Paint::RadialGradient(grad) = root_paint_glyph(&result, &colr, "K")
            .paint()
            .expect("Valid paint")
        else {
            panic!("Expected RadialGradient");
        };

        let values = (
            (grad.x0().to_i16(), grad.y0().to_i16()),
            grad.radius0().to_u16(),
            (grad.x1().to_i16(), grad.y1().to_i16()),
            grad.radius1().to_u16(),
        );
        assert_eq!(values, ((303, 250), 0, (303, 250), 346), "p0, r0, p1, r1");
    }

    /// A Glyphs 4 radial gradient runs from a circle at 'start' to one at
    /// 'end', with radii relative to the bbox: multiples of sqrt(width * height)
    #[test]
    fn colr_gradient_glyphs4_radial() {
        let source =
            std::fs::read_to_string(testdata_dir().join("glyphs4/COLRv1-gradient.glyphs")).unwrap();
        // Glyph K, bbox (63, 0) to (542, 500)
        let k_gradient = "angle = 0;\nend = (0.5,0.5);\nendRadius = 0.70743;\nstart = (0.5,0.5);\n";
        assert_eq!(source.matches(k_gradient).count(), 1);
        let source = source.replace(
            k_gradient,
            "angle = 30;\nend = (0.6,0.7);\nendRadius = 0.6;\nstart = (0.3,0.3);\nstartRadius = 0.1;\n",
        );
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().join("COLRv1-radial.glyphs");
        std::fs::write(&path, source).unwrap();
        let result = TestCompile::compile_source(path.to_str().unwrap());
        let colr = result.font().colr().expect("COLR");

        let Paint::RadialGradient(grad) = root_paint_glyph(&result, &colr, "K")
            .paint()
            .expect("Valid paint")
        else {
            panic!("Expected RadialGradient");
        };
        let values = (
            (grad.x0().to_i16(), grad.y0().to_i16()),
            grad.radius0().to_u16(),
            (grad.x1().to_i16(), grad.y1().to_i16()),
            grad.radius1().to_u16(),
        );
        // What Glyphs 4.1.1 exports for this gradient; it ignores the angle.
        //   p0 = (63 + 479 * 0.3, 500 * 0.3), r0 = 0.1 * sqrt(479 * 500)
        //   p1 = (63 + 479 * 0.6, 500 * 0.7), r1 = 0.6 * sqrt(479 * 500)
        assert_eq!(values, ((207, 150), 49, (350, 350), 294), "p0, r0, p1, r1");
    }

    #[test]
    fn colr_gradient_radial_outside_bbox() {
        // Test radial gradient with center outside the bounding box
        let result = TestCompile::compile_source("glyphs3/COLRv1-gradient.glyphs");
        let colr = result.font().colr().expect("COLR");

        // Glyph L has bbox (63, 0) to (542, 500) -> width=479, height=500
        // Radial gradient with center at x=-0.2 (outside bbox to the left), y=0.5
        // Expected absolute coordinates:
        //   center_x = 63 + 479*(-0.2) = 63 - 95.8 ≈ -33
        //   center_y = 0 + 500*0.5 = 250
        //   p0 = p1: (-33, 250)
        //   r0: 0 (default)
        //   r1: max distance from (-96, 250) in bbox-relative coords to all corners
        //     Distance to (479, 0): sqrt((479-(-96))^2 + (0-250)^2) = sqrt(575^2 + 250^2) ~= 627
        let Paint::RadialGradient(grad) = root_paint_glyph(&result, &colr, "L")
            .paint()
            .expect("Valid paint")
        else {
            panic!("Expected RadialGradient");
        };

        let values = (
            (grad.x0().to_i16(), grad.y0().to_i16()),
            grad.radius0().to_u16(),
            (grad.x1().to_i16(), grad.y1().to_i16()),
            grad.radius1().to_u16(),
        );
        assert_eq!(values, ((-33, 250), 0, (-33, 250), 627), "p0, r0, p1, r1");
    }

    #[test]
    fn colr_clipbox_quantization() {
        use write_fonts::read::tables::colr::ClipBox;

        let result = TestCompile::compile_source("glyphs3/COLRv1-gradient.glyphs");
        let colr = result.font().colr().expect("COLR");
        let clip_list = colr
            .clip_list()
            .expect("offset")
            .expect("ClipList should exist");

        for clip in clip_list.clips() {
            let clip_box = clip.clip_box(clip_list.offset_data()).expect("ClipBox");
            let (x_min, y_min, x_max, y_max) = match clip_box {
                ClipBox::Format1(cb) => (cb.x_min(), cb.y_min(), cb.x_max(), cb.y_max()),
                ClipBox::Format2(cb) => (cb.x_min(), cb.y_min(), cb.x_max(), cb.y_max()),
            };

            // All glyphs in this test file have bbox (63, 0, 542, 500)
            // which quantizes to (0, 0, 600, 500) with factor 100 (1000 upem)
            let coords = (
                x_min.to_i16(),
                y_min.to_i16(),
                x_max.to_i16(),
                y_max.to_i16(),
            );
            assert_eq!(coords, (0, 0, 600, 500), "quantized ClipBox coordinates");
        }
    }

    #[test]
    fn colr_cliprun() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-cliprun.glyphs");
        let colr = result.font().colr().unwrap();
        assert_eq!(
            vec![(1, 2)],
            colr.clip_list()
                .unwrap()
                .unwrap()
                .clips()
                .iter()
                .map(|c| (c.start_glyph_id().to_u32(), c.end_glyph_id().to_u32()))
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn colr_no_cliplist_for_variable_font() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-var.glyphs");
        let font = result.font();
        font.fvar().expect("fvar");
        let colr = font.colr().unwrap();
        let base_glyph_list = colr.base_glyph_list().unwrap().unwrap();
        assert_eq!(1, base_glyph_list.num_base_glyph_paint_records());
        assert!(colr.clip_list().is_none());
    }

    #[test]
    fn colr_split_not_required() {
        // Only one paint, no need to split blah.color#
        let result = TestCompile::compile_source("glyphs3/COLRv1-grayscale.glyphs");
        assert_eq!(
            vec![".notdef", "A"],
            result
                .fe_context
                .glyph_order
                .get()
                .names()
                .map(|gn| gn.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn colr_split_based_on_paint_type() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-gradientsolid.glyphs");
        assert_eq!(
            vec![".notdef", "A", "A.color0", "A.color1"],
            result
                .fe_context
                .glyph_order
                .get()
                .names()
                .map(|gn| gn.as_str())
                .collect::<Vec<_>>()
        );
        let colr = result.font().colr().unwrap();
        assert!(matches!(
            root_paint(&result, &colr, "A"),
            Paint::ColrLayers(_)
        ));
        let layer_list = colr
            .layer_list()
            .expect("A layer list")
            .expect("A valid layer list");
        let layers = layer_list
            .paints()
            .iter()
            .map(|p| {
                let Ok(Paint::Glyph(paint_glyph)) = p else {
                    panic!("Bad paint");
                };
                paint_glyph.paint().unwrap()
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            layers.as_slice(),
            [Paint::LinearGradient(_), Paint::Solid(_),]
        ));
    }

    #[test]
    fn colr_split_based_on_paint_same_paint() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-manyshapes-per-glyph.glyphs");
        assert_eq!(
            vec![
                ".notdef", "A", "B", "A.color0", "A.color1", "B.color0", "B.color1"
            ],
            result
                .fe_context
                .glyph_order
                .get()
                .names()
                .map(|gn| gn.as_str())
                .collect::<Vec<_>>()
        );
        let colr = result.font().colr().unwrap();

        let Paint::ColrLayers(a_layers) = root_paint(&result, &colr, "A") else {
            panic!("Expected ColrLayers for glyph A");
        };
        let Paint::ColrLayers(b_layers) = root_paint(&result, &colr, "B") else {
            panic!("Expected ColrLayers for glyph B");
        };

        // "A" should point to layers 0-1, "B" should point to layers 2-3
        // We had a bug where both had first_layer_index=0 instead
        // https://github.com/googlefonts/fontc/issues/1767
        assert_eq!(
            (a_layers.first_layer_index(), a_layers.num_layers()),
            (0, 2),
            "Glyph A: FirstLayerIndex, NumLayers"
        );
        assert_eq!(
            (b_layers.first_layer_index(), b_layers.num_layers()),
            (2, 2),
            "Glyph B: FirstLayerIndex, NumLayers"
        );

        let layer_list = colr
            .layer_list()
            .expect("A layer list")
            .expect("A valid layer list");
        let layers = layer_list
            .paints()
            .iter()
            .map(|p| {
                let Ok(Paint::Glyph(paint_glyph)) = p else {
                    panic!("Bad paint");
                };
                paint_glyph.paint().unwrap()
            })
            .collect::<Vec<_>>();
        let [
            Paint::LinearGradient(g0),
            Paint::LinearGradient(g1),
            Paint::LinearGradient(g2),
            Paint::LinearGradient(g3),
        ] = layers.as_slice()
        else {
            panic!("Expected 4 LinearGradients");
        };

        let coords = [g0, g1, g2, g3].map(|g| {
            (
                (g.x0().to_i16(), g.y0().to_i16()),
                (g.x1().to_i16(), g.y1().to_i16()),
                (g.x2().to_i16(), g.y2().to_i16()),
            )
        });

        assert_eq!(
            coords,
            [
                // A.color0: red->blue linear gradient, bbox(263,0,542,500), start(0.1,0.1), end(0.9,0.9)
                ((291, 50), (514, 450), (691, -173)),
                // A.color1: green->cyan linear gradient, bbox(63,0,342,300), start(0.1,0.1), end(0.9,0.9)
                ((91, 30), (314, 270), (331, -193)),
                // B.color0: green->cyan with DIFFERENT geometry, bbox(467,0,746,500)
                // start(0.7111,0.1428), end(0.2515,0.8412). This verifies that we do split despite
                // same gradient type & colors: https://github.com/googlefonts/fontc/issues/1766
                ((665, 71), (537, 421), (1015, 200)),
                // B.color1: green->cyan (same as A.color1)
                ((91, 30), (314, 270), (331, -193)),
            ],
            "p0, p1, p2 for gradients A.color0, A.color1, B.color0, B.color1"
        );
    }

    fn assert_colr0(compile: &TestCompile, expected: &[(&str, &[(&str, u16)])]) {
        let colr = compile.font().colr().unwrap();
        let layers = colr
            .layer_records()
            .expect("A layer list")
            .expect("A valid layer list");
        assert_eq!(0, colr.version());
        let actual: Vec<(String, Vec<(String, u16)>)> = colr
            .base_glyph_records()
            .expect("v0 records")
            .expect("Valid v0 records")
            .iter()
            .map(|g| {
                (
                    compile
                        .get_glyph_name(g.glyph_id())
                        .expect("Valid gids")
                        .to_string(),
                    (g.first_layer_index()..(g.first_layer_index() + g.num_layers()))
                        .map(|i| layers[i as usize])
                        .map(|l| {
                            (
                                compile
                                    .get_glyph_name(l.glyph_id())
                                    .expect("Valid gids")
                                    .to_string(),
                                l.palette_index(),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let expected: Vec<(String, Vec<(String, u16)>)> = expected
            .iter()
            .map(|(name, layers)| {
                (
                    name.to_string(),
                    layers.iter().map(|(n, i)| (n.to_string(), *i)).collect(),
                )
            })
            .collect();
        assert_eq!(expected, actual);
    }

    #[test]
    fn colr0_1layer() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-1layer.glyphs");
        assert_colr0(&result, &[("A", &[("A.color0", 1)])]);
    }

    #[test]
    fn colr0_2layers() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-2layers.glyphs");
        assert_colr0(&result, &[("A", &[("A.color0", 1), ("A.color1", 0)])]);
    }

    #[test]
    fn colr0_components_reference_palette_layer_glyphs() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-components.glyphs");
        assert_colr0(
            &result,
            &[
                ("A", &[("A.color0", 1), ("A.color1", 0)]),
                ("acute", &[("acute.color0", 1)]),
                (
                    "Aacute",
                    &[
                        ("Aacute.color0", 0),
                        ("Aacute.color1", 1),
                        ("Aacute.color2", 2),
                    ],
                ),
            ],
        );
        let components = |name: &str| -> Vec<GlyphId> {
            let RawGlyph::Composite(glyph) = result.read_be_glyph(name) else {
                panic!("{name} should be a composite");
            };
            glyph.components().iter().map(|c| c.glyph).collect()
        };
        let gids = |names: &[&str]| -> Vec<GlyphId16> {
            names.iter().map(|n| result.get_gid(n)).collect()
        };
        assert_eq!(
            components("Aacute.color0"),
            gids(&["A.color1", "acute", "dot", "cedilla"])
        );
        assert_eq!(
            components("Aacute.color1"),
            gids(&["A.color0", "acute.color0"])
        );
        assert_eq!(components("Aacute.color2"), gids(&["A"]));
    }

    #[test]
    fn colr0_from_ufo() {
        let result = TestCompile::compile_source("COLRv0-var/COLRv0-Regular.ufo");
        assert_colr0(&result, &[("a", &[("a.color0", 0), ("a.color1", 1)])]);
    }

    #[test]
    fn colr0_from_variable_designspace() {
        let result = TestCompile::compile_source("COLRv0-var/COLRv0-var.designspace");
        // Same COLR structure as the static UFO — COLRv0 is not variable
        assert_colr0(&result, &[("a", &[("a.color0", 0), ("a.color1", 1)])]);
        // Should be a variable font with fvar and gvar
        let font = result.font();
        font.fvar().expect("fvar table for variable font");
        font.gvar().expect("gvar table for outline variations");
    }

    #[test]
    fn colr0_from_variable_glyphs() {
        let result = TestCompile::compile_source("glyphs3/COLRv0-2masters-brace.glyphs");
        // Same COLR structure as the single-master case
        assert_colr0(&result, &[("A", &[("A.color0", 1), ("A.color1", 0)])]);
        // The color glyphs interpolate between the masters instead of being
        // frozen at the default one, and the intermediate color layer
        // (colorPalette 1, wght 550) contributes a second gvar tuple to
        // A.color0 only; in particular the base glyph must not absorb it as
        // one of its own sources. Matches fontmake with glyphsLib >= 6.14.0.
        assert_eq!(gvar_tuple_count(&result, "A"), 1);
        assert_eq!(gvar_tuple_count(&result, "A.color0"), 2);
        assert_eq!(gvar_tuple_count(&result, "A.color1"), 1);
    }

    #[test]
    fn colr0_component_anchors_are_not_propagated() {
        // The color layer's mark component attaches to top at the default
        // master and top_1 elsewhere. Propagation into the split glyph would
        // create top_1 without a default value, as in Cairo Play.
        let result = TestCompile::compile_source("glyphs3/COLRv0-component-anchors.glyphs");
        let anchors_of = |glyph_name: &str| {
            result
                .fe_context
                .get_anchor(glyph_name)
                .anchors
                .iter()
                .map(|anchor| (anchor.original_name.to_string(), anchor.positions.len()))
                .collect::<Vec<_>>()
        };
        // Keep the color layer's explicit anchor, without gaining top/top_1
        // from its components.
        assert_eq!(vec![("bottom".to_string(), 2)], anchors_of("A.color0"));

        // The ordinary base glyph still gets its component's anchors.
        assert!(anchors_of("A").iter().any(|(name, _)| name == "top"));
    }

    #[test]
    fn colr0_from_ufo_multi_palette() {
        let result = TestCompile::compile_source("COLRv0-multi-palette.ufo");
        // Two base glyphs: "a" with 2 layers, "b" with 1 layer
        assert_colr0(
            &result,
            &[
                ("a", &[("a.color0", 0), ("a.color1", 1)]),
                ("b", &[("b.color0", 0)]),
            ],
        );
        // Verify CPAL has 2 palettes
        let cpal = result.font().cpal().expect("CPAL table");
        assert_eq!(cpal.num_palettes(), 2);
    }

    // Expected values in the COLRv1-static.ufo tests were checked against
    // fontmake 3.12.2 / fontTools 4.67.0, except the radial clip: fontc keeps
    // the zero-width contour that fontmake removes (see the clip-box test).
    #[test]
    fn colrv1_ufo_palette_indices_and_alpha() {
        let result = TestCompile::compile_source("COLRv1-static.ufo");
        let font = result.font();
        let colr = font.colr().unwrap();
        assert_eq!(colr.version(), 1);
        let cpal = font.cpal().unwrap();
        assert_eq!((cpal.num_palettes(), cpal.num_palette_entries()), (2, 2));
        let colors = cpal.color_records_array().unwrap().unwrap();
        let palettes = cpal
            .color_record_indices()
            .iter()
            .map(|start| {
                colors[start.get() as usize..start.get() as usize + 2]
                    .iter()
                    .map(|c| (c.red(), c.green(), c.blue(), c.alpha()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            palettes,
            [
                vec![(255, 0, 0, 255), (255, 0, 0, 255)],
                vec![(0, 0, 255, 255), (0, 255, 0, 128)],
            ]
        );

        // The duplicate colors in palette 0 differ in palette 1: resolving a
        // palette index back from its color would change the second palette.
        let solid_glyph = root_paint_glyph(&result, &colr, "solid");
        assert_eq!(solid_glyph.glyph_id(), result.get_gid("shape"));
        let Paint::Solid(solid) = solid_glyph.paint().unwrap() else {
            panic!("Expected solid paint");
        };
        assert_eq!((solid.palette_index(), solid.alpha().to_f32()), (1, 0.5));

        // Legacy [glyph, index] pairs still become COLRv0 records.
        let v0_records = colr.base_glyph_records().unwrap().unwrap();
        assert_eq!(v0_records.len(), 1);
        assert_eq!(v0_records[0].glyph_id(), result.get_gid("legacy"));
        let v0_layers = colr.layer_records().unwrap().unwrap();
        assert_eq!(
            (v0_layers[0].glyph_id(), v0_layers[0].palette_index()),
            (result.get_gid("shape"), 1)
        );
    }

    // Unlike Glyphs gradients, UFO paint coordinates are already absolute.
    #[test]
    fn colrv1_ufo_gradients_use_absolute_coordinates() {
        use write_fonts::read::tables::colr::Extend;

        let result = TestCompile::compile_source("COLRv1-static.ufo");
        let font = result.font();
        let colr = font.colr().unwrap();

        let Paint::LinearGradient(linear) =
            root_paint_glyph(&result, &colr, "linear").paint().unwrap()
        else {
            panic!("Expected linear gradient");
        };
        assert_eq!(
            [
                linear.x0(),
                linear.y0(),
                linear.x1(),
                linear.y1(),
                linear.x2(),
                linear.y2()
            ]
            .map(|v| v.to_i16()),
            [-20, 40, 600, 80, 75, 900]
        );

        let radial_glyph = root_paint_glyph(&result, &colr, "radial");
        assert_eq!(radial_glyph.glyph_id(), result.get_gid("zeroWidth"));
        let Paint::RadialGradient(radial) = radial_glyph.paint().unwrap() else {
            panic!("Expected radial gradient");
        };
        assert_eq!(
            [radial.x0(), radial.y0(), radial.x1(), radial.y1()].map(|v| v.to_i16()),
            [-100, 20, 400, 500]
        );
        assert_eq!(
            (radial.radius0().to_u16(), radial.radius1().to_u16()),
            (30, 700)
        );

        for (line, extend) in [
            (linear.color_line().unwrap(), Extend::Repeat),
            (radial.color_line().unwrap(), Extend::Reflect),
        ] {
            assert_eq!(line.extend(), extend);
            assert_eq!(color_stops(&line), [(-0.25, 1, 0.25), (0.75, 0, 0.75)]);
        }
    }

    // Expected circles match fontTools.colorLib's containment-preserving rounding.
    #[rstest]
    #[case([1.5, 1.5, 0.5, 0.499, 0.499, 2.499], [0, 0, 1, 0, 0, 2])]
    #[case([0.5, 0.0, 0.0, 9.4, 0.0, 8.8], [-1, 0, 0, 9, 0, 9])]
    #[case([0.0, 0.0, 1.49, 0.0, 0.0, 1.0], [0, 0, 2, 0, 0, 1])]
    #[case([0.5000001, 0.0, 0.5000001, 0.499999, 0.0, 0.4999999], [0, 0, 0, 0, 0, 0])]
    fn colrv1_ufo_radial_rounding_preserves_containment(
        #[case] circles: [f64; 6],
        #[case] expected: [i32; 6],
    ) {
        let temp = tempdir().unwrap();
        let ufo = temp.path().join("Radial.ufo");
        copy_dir(&testdata_dir().join("COLRv1-static.ufo"), &ufo);
        let coordinates = ["x0", "y0", "r0", "x1", "y1", "r1"]
            .into_iter()
            .zip(circles)
            .map(|(key, value)| format!("<key>{key}</key><real>{value}</real>"))
            .collect::<String>();
        fs::write(ufo.join("lib.plist"), format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>com.github.googlei18n.ufo2ft.colorPalettes</key>
<array><array><array><integer>1</integer><integer>0</integer><integer>0</integer><integer>1</integer></array></array></array>
<key>com.github.googlei18n.ufo2ft.colorLayers</key><dict><key>radial</key><dict>
<key>Format</key><integer>10</integer><key>Glyph</key><string>shape</string>
<key>Paint</key><dict><key>Format</key><integer>6</integer>
<key>ColorLine</key><dict><key>ColorStop</key><array>
<dict><key>StopOffset</key><integer>0</integer><key>PaletteIndex</key><integer>0</integer></dict>
</array></dict>{coordinates}
</dict></dict></dict></dict></plist>"#)).unwrap();
        let result = TestCompile::compile_source(ufo.to_str().unwrap());
        let font = result.font();
        let colr = font.colr().unwrap();
        let Paint::RadialGradient(radial) =
            root_paint_glyph(&result, &colr, "radial").paint().unwrap()
        else {
            panic!("Expected radial gradient");
        };
        assert_eq!(
            [
                i32::from(radial.x0().to_i16()),
                i32::from(radial.y0().to_i16()),
                i32::from(radial.radius0().to_u16()),
                i32::from(radial.x1().to_i16()),
                i32::from(radial.y1().to_i16()),
                i32::from(radial.radius1().to_u16()),
            ],
            expected,
        );
    }

    #[test]
    fn colrv1_ufo_transformed_color_glyph_references() {
        let result = TestCompile::compile_source("COLRv1-static.ufo");
        let font = result.font();
        let colr = font.colr().unwrap();

        let transformed = layer_leaves(&colr, root_paint(&result, &colr, "transformed"));
        let [Paint::Translate(translate), Paint::Transform(transform)] = transformed.as_slice()
        else {
            panic!("Expected translated and transformed color references");
        };
        assert_eq!(
            (translate.dx().to_i16(), translate.dy().to_i16()),
            (300, -50)
        );
        // A color glyph reference, not an outline reference.
        assert_eq!(
            color_glyph_id(translate.paint().unwrap()),
            result.get_gid("solid")
        );
        assert_eq!(
            color_glyph_id(transform.paint().unwrap()),
            result.get_gid("linear")
        );
        let matrix = transform.transform().unwrap();
        // The negative half-step in dy rounds toward positive infinity, per OT.
        assert_eq!(
            [
                matrix.xx(),
                matrix.yx(),
                matrix.xy(),
                matrix.yy(),
                matrix.dx(),
                matrix.dy()
            ]
            .map(|v| v.to_f64()),
            [1.0, -0.5, 0.25, 1.5, 30.0, -20.0]
        );
    }

    // Expanding nested layer slices must preserve source drawing order,
    // whether or not the compiler combines the groups into one slice.
    #[test]
    fn colrv1_ufo_nested_layers_preserve_drawing_order() {
        let result = TestCompile::compile_source("COLRv1-static.ufo");
        let font = result.font();
        let colr = font.colr().unwrap();

        let nested = layer_leaves(&colr, root_paint(&result, &colr, "nested"));
        let [
            Paint::Glyph(foreground),
            Paint::ColrGlyph(reference),
            Paint::Translate(translate),
        ] = nested.as_slice()
        else {
            panic!("Expected foreground, radial reference, then translated solid reference");
        };
        let Paint::Solid(foreground) = foreground.paint().unwrap() else {
            panic!("Expected foreground paint");
        };
        assert_eq!(
            (foreground.palette_index(), foreground.alpha().to_f32()),
            (65535, 0.75)
        );
        assert_eq!(reference.glyph_id(), result.get_gid("radial"));
        assert_eq!(
            (translate.dx().to_i16(), translate.dy().to_i16()),
            (-30, 50)
        );
        assert_eq!(
            color_glyph_id(translate.paint().unwrap()),
            result.get_gid("solid")
        );
    }

    // Empty fallback outlines on the base glyphs do not describe the color
    // bounds: clip boxes follow the referenced outlines and transforms.
    #[test]
    fn colrv1_ufo_automatic_clip_boxes() {
        let result = TestCompile::compile_source_keeping_overlaps("COLRv1-static.ufo");
        let font = result.font();
        let colr = font.colr().unwrap();

        let expected = BTreeMap::from([
            (result.get_gid("solid"), (0, 0, 300, 400)),
            (result.get_gid("linear"), (0, 0, 300, 400)),
            // The zero-width outline still has points to bound. fontmake
            // drops that degenerate contour at the glyf level instead.
            (result.get_gid("radial"), (0, 0, 100, 400)),
            (result.get_gid("transformed"), (0, -100, 600, 500)),
            (result.get_gid("nested"), (-100, 0, 300, 400)),
            // The transformed outline's control points, not its transformed
            // bounding box: a diamond rotated by 45 degrees is much narrower.
            (result.get_gid("rotated"), (-300, 100, 200, 600)),
            // An unbounded sibling layer contributes nothing, as in fontTools.
            // 'fill' draws no outline at all, so it has no clip box and the
            // build does not fail; 'legacy' is a COLRv0 record.
            (result.get_gid("unbounded"), (0, 0, 300, 400)),
        ]);
        assert_eq!(clip_boxes(&colr), expected);
    }

    // Explicit clips disable automatic clips for every glyph, including the
    // unbounded 'fill' graph that would otherwise need its bounds computed.
    #[test]
    fn colrv1_ufo_explicit_clips_replace_automatic_clips() {
        let temp = tempdir().unwrap();
        let ufo = temp.path().join("ExplicitClips.ufo");
        copy_dir(&testdata_dir().join("COLRv1-static.ufo"), &ufo);
        let lib_path = ufo.join("lib.plist");
        let mut lib = fs::read_to_string(&lib_path).unwrap();
        lib.insert_str(lib.rfind("</dict>").unwrap(), r#"
          <key>com.github.googlei18n.ufo2ft.colrClipBoxes</key>
          <array><array>
            <array><string>linear</string><string>solid</string></array>
            <array><integer>-25</integer><integer>10</integer><integer>225</integer><integer>340</integer></array>
          </array></array>
        "#);
        fs::write(lib_path, lib).unwrap();
        let result = TestCompile::compile_source(ufo.to_str().unwrap());
        let font = result.font();
        let colr = font.colr().unwrap();
        assert_eq!(
            clip_boxes(&colr),
            BTreeMap::from([
                (result.get_gid("solid"), (-25, 10, 225, 340)),
                (result.get_gid("linear"), (-25, 10, 225, 340)),
            ])
        );
    }

    #[rstest]
    #[case("glyphs2/IncompatibleUnexported.glyphs")]
    #[case("glyphs3/IncompatibleUnexported.glyphs")]
    #[case("designspace_from_glyphs/IncompatibleUnexported.designspace")]
    fn skip_unexported_glyph_anchors(#[case] source: &str) {
        let result = TestCompile::compile_source(source);
        assert!(result.contains_glyph("A"));
        assert!(result.contains_glyph("space"));
        assert!(!result.contains_glyph("doesnt_matter"));
    }

    #[test]
    fn feature_variation_lookup_order_like_fontmake() {
        // when we generate lookups from designspace rules, we want the lookups
        // (in the lookup list) to be ordered like fontmake, which means sorted
        // by the glyphnames of the rules, not the GIDs.

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let result = TestCompile::compile_source("dspace_rules/Basic.designspace");
        let gsub = result.font().gsub().unwrap();
        let features = gsub.feature_list().unwrap();
        let all_referenced_lookups = features
            .feature_records()
            .iter()
            .flat_map(|rec| {
                rec.feature(features.offset_data())
                    .unwrap()
                    .lookup_list_indices()
            })
            .map(|x| x.get())
            .collect::<HashSet<_>>();
        let lookups = gsub.lookup_list().unwrap();

        // these are the lookups referenced via the feature substitution
        assert!(!all_referenced_lookups.contains(&0));
        assert!(!all_referenced_lookups.contains(&1));

        let one = lookups.lookups().get(0).unwrap();
        let two = lookups.lookups().get(1).unwrap();

        fn get_first_gid_or_die_trying(lookup: SubstitutionLookup) -> GlyphId {
            match lookup {
                SubstitutionLookup::Single(sub) => match sub.subtables().get(0).unwrap() {
                    SingleSubst::Format1(sub) => sub.coverage().unwrap().iter().next().unwrap(),
                    SingleSubst::Format2(sub) => sub.coverage().unwrap().iter().next().unwrap(),
                    _ => panic!("oops"),
                },
                _ => panic!("oops"),
            }
        }

        let one_gid = get_first_gid_or_die_trying(one);
        let two_gid = get_first_gid_or_die_trying(two);

        assert_eq!(result.get_gid("bar"), one_gid);
        assert_eq!(result.get_gid("plus"), two_gid);
    }

    #[test]
    fn rvrn_aalt_lookup_order() {
        // do we put lookups in the right order?
        // - aalt goes at the front
        // - except for rvrn, which goes at the front-front
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let result = TestCompile::compile_source("dspace_rules/Basic.designspace");
        let gsub = result.font().gsub().unwrap();
        let feature_list = gsub.feature_list().unwrap();
        assert_eq!(feature_list.feature_records().len(), 3);
        assert_eq!(
            feature_list
                .feature_records()
                .iter()
                .map(|rec| rec.feature_tag())
                .collect::<Vec<_>>(),
            ["aalt", "rvrn", "salt"]
        );
        let salt = feature_list.feature_records()[2];
        let aalt = feature_list.feature_records()[0];
        // rvrn is 0 & 1
        // aalt is 2
        // salt is 3
        assert_eq!(
            aalt.feature(feature_list.offset_data())
                .unwrap()
                .lookup_list_indices(),
            [2]
        );
        assert_eq!(
            salt.feature(feature_list.offset_data())
                .unwrap()
                .lookup_list_indices(),
            [3]
        );
    }

    fn get_first_feature_substitution(
        gsub: write_fonts::read::tables::gsub::Gsub,
        expected_sub_idx: usize,
    ) -> write_fonts::read::tables::layout::Feature {
        let featvars = gsub.feature_variations().unwrap().unwrap();
        let var_rec = featvars.feature_variation_records()[0];
        let feature_substitution = var_rec
            .feature_table_substitution(featvars.offset_data())
            .unwrap()
            .unwrap();

        let sub_record = feature_substitution.substitutions()[0];

        assert_eq!(sub_record.feature_index() as usize, expected_sub_idx);
        sub_record
            .alternate_feature(feature_substitution.offset_data())
            .unwrap()
    }

    #[test]
    fn designspace_rvrn_feature_variation() {
        // do we create a feature variation record, pointing at the expected values?
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let result = TestCompile::compile_source("dspace_rules/Basic.designspace");
        let gsub = result.font().gsub().unwrap();
        let feature_list = gsub.feature_list().unwrap();
        let rvrn_idx = feature_list
            .feature_records()
            .iter()
            .position(|rec| rec.feature_tag() == "rvrn")
            .unwrap();
        let rvrn = feature_list.feature_records()[rvrn_idx];
        // base rvrn feature has no lookups
        assert!(
            rvrn.feature(feature_list.offset_data())
                .unwrap()
                .lookup_list_indices()
                .is_empty()
        );

        let rvrn_replacement = get_first_feature_substitution(gsub, rvrn_idx);
        // rvrn at the front
        assert_eq!(rvrn_replacement.lookup_list_indices(), [0, 1]);
    }

    #[test]
    fn glyphs_feature_variations() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let result = TestCompile::compile_source("glyphs3/LibreFranklin-bracketlayer.glyphs");
        let gsub = result.font().gsub().unwrap();
        let lookup_list = gsub.lookup_list().unwrap();
        assert_eq!(lookup_list.lookup_count(), 1);
        let feature_list = gsub.feature_list().unwrap();
        // by default, glyphsLib puts feature variations in rvrn
        let rvrn_idx = feature_list
            .feature_records()
            .iter()
            .position(|rec| rec.feature_tag() == "rvrn")
            .unwrap();
        let rvrn = feature_list.feature_records()[rvrn_idx];
        // base rvrn feature has no lookups
        assert!(
            rvrn.feature(feature_list.offset_data())
                .unwrap()
                .lookup_list_indices()
                .is_empty()
        );

        let rvrn_replacement = get_first_feature_substitution(gsub, rvrn_idx);
        assert_eq!(rvrn_replacement.lookup_list_indices(), [0]);
    }

    #[test]
    fn glyphs_feature_variations_custom_feature() {
        // honor the 'Feature for Feature Variations' key
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let result = TestCompile::compile_source("glyphs2/WorkSans-minimal-bracketlayer.glyphs");
        let gsub = result.font().gsub().unwrap();
        let lookup_list = gsub.lookup_list().unwrap();
        assert_eq!(lookup_list.lookup_count(), 1);
        let feature_list = gsub.feature_list().unwrap();
        assert_eq!(feature_list.feature_records().len(), 1);
        assert_eq!(feature_list.feature_records()[0].feature_tag(), "rclt");

        let replacement = get_first_feature_substitution(gsub, 0);
        assert_eq!(replacement.lookup_list_indices(), [0]);
    }

    #[test]
    fn glyphs_fea_include_file() {
        // ensure that we resolve inclue statements in glyphs sources
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let result = TestCompile::compile_source("glyphs_fea_include/glyphs_include.glyphs");
        let gsub = result.font().gsub().unwrap();
        let feature_list = gsub.feature_list().unwrap();
        assert_eq!(feature_list.feature_records().len(), 1);
        assert_eq!(feature_list.feature_records()[0].feature_tag(), "test");
    }

    #[rstest]
    #[case("glyphs3/InstancePostscript.glyphs")]
    #[case("glyphs2/InstancePostscript.glyphs")]
    fn compile_instance_postscript_names(#[case] source: &str) {
        let result = TestCompile::compile_source(source);
        let font = result.font();

        let fvar = font.fvar().unwrap();
        let name = font.name().unwrap();

        let actual = fvar
            .instances()
            .unwrap()
            .iter()
            .map(|instance| {
                instance
                    .unwrap()
                    .post_script_name_id
                    .map(|id| resolve_name(&name, id).unwrap())
            })
            .collect::<Vec<_>>();

        assert_eq!(
            actual,
            vec![
                None,
                Some("PostMedium".to_string()),
                Some("PostBold".to_string())
            ]
        );
    }

    #[test]
    fn dont_compile_instance_postscript_names_if_none() {
        let result = TestCompile::compile_source("glyphs3/InstanceNoPostscript.glyphs");
        let font = result.font();

        let fvar = font.fvar().unwrap();

        assert!(
            fvar.instances()
                .unwrap()
                .iter()
                .all(|instance| instance.unwrap().post_script_name_id.is_none())
        );
    }

    #[rstest]
    #[case::yes(true)]
    #[case::no(false)]
    fn rename_glyphs_to_production_names(#[case] use_adobe_style_post_names: bool) {
        let result = TestCompile::compile("glyphs3/ProductionNames.glyphs", |mut args| {
            args.flags
                .set(Flags::PRODUCTION_NAMES, use_adobe_style_post_names);
            args
        });

        let raw_post = dump_table(result.be_context.post.get().as_ref()).unwrap();
        let post = Post::read(FontData::new(&raw_post)).unwrap();

        if use_adobe_style_post_names {
            assert_eq!(post.glyph_name(result.get_gid("A")), Some("A"));
            assert_eq!(post.glyph_name(result.get_gid("idotless")), Some("uni0131"));
            assert_eq!(post.glyph_name(result.get_gid("nbspace")), Some("uni00A0"));
            // We don't check if user-defined prod names actually follow AGL rules;
            // e.g. in this case 'uni' prefix is NOT followed by groups of 4 hex digits
            assert_eq!(
                post.glyph_name(result.get_gid("invalid_prod_name")),
                Some("uni99")
            );
            // We just strip invalid PS characters (e.g. hyphens)
            assert_eq!(
                post.glyph_name(result.get_gid("foobar-cy")),
                Some("foobarcy")
            );
            // number suffixes are added to avoid duplicates
            assert_eq!(
                post.glyph_name(result.get_gid("foobarcy")),
                Some("foobarcy.1")
            );
            assert_eq!(
                post.glyph_name(result.get_gid("foobarcy.1")),
                Some("foobarcy.1.1")
            );
            assert_eq!(
                post.glyph_name(result.get_gid("duplicate.1")),
                Some("uniF8FF")
            );
            assert_eq!(
                post.glyph_name(result.get_gid("duplicate.2")),
                Some("uniF8FF.1")
            );
            assert_eq!(
                post.glyph_name(result.get_gid("A_nbspace_idotless")),
                Some("uni004100A00131")
            );
            assert_eq!(
                post.glyph_name(result.get_gid("A_nbspace_idotless.ss01")),
                Some("uni004100A00131.ss01")
            );
        } else {
            // original names are preserved
            let glyph_order = result.fe_context.glyph_order.get();
            for name in glyph_order.iter().map(|(_, name)| name.as_str()) {
                assert_eq!(post.glyph_name(result.get_gid(name)), Some(name));
            }
        }
    }

    #[rstest]
    #[case("glyphs3/DontUseProductionNames.glyphs")]
    #[case("glyphs2/DontUseProductionNames.glyphs")]
    #[case("designspace_from_glyphs/DontuseProductionNames.designspace")]
    fn dont_use_production_names_custom_parameter(#[case] source: &str) {
        // these sources have the "Don't use Production Names" custom parameter set to true
        // (or the ufo2ft equivalent "useProductionNames" lib key set to false).
        let result = TestCompile::compile_source(source);
        let font = result.font();
        let post = font.post().unwrap();

        // this would have been 'uni00A0' if glyphs had been renamed to production names
        assert_eq!(post.glyph_name(result.get_gid("nbspace")), Some("nbspace"));
    }

    /// End-to-end test that `vhea` is built correctly.
    #[rstest]
    #[case("glyphs2/Vertical.glyphs")]
    #[case("Vertical.ufo")]
    fn compile_vertical_typesetting_header(#[case] source: &str) {
        let result = TestCompile::compile_source(source);
        let font = result.font();

        let maxp = font.maxp().unwrap();
        let vhea = font.vhea().expect("should include vertical table");

        // Explicit global metrics in sources.
        assert_eq!(vhea.version(), Version16Dot16::VERSION_1_1);
        assert_eq!(vhea.ascender().to_i16(), 3456);
        assert_eq!(vhea.descender().to_i16(), -789);
        assert_eq!(vhea.line_gap().to_i16(), 12);

        assert_eq!(vhea.caret_slope_rise(), 500);
        assert_eq!(vhea.caret_slope_run(), 1000);
        assert_eq!(vhea.caret_offset(), 250);

        // Derived from glyph metrics; all glyphs need full vertical metrics
        // except the last one, as it shares it predecessor's advance.
        assert_eq!(vhea.number_of_long_ver_metrics(), maxp.num_glyphs() - 1);

        // Derived from glyph metrics and outlines. To make the calculations
        // below more obvious, 'a' has been given extreme values to take the
        // crown for all of them.
        let big_advance = 3333;
        let big_v_origin = 2500;
        let (big_y_max, big_y_min) = (8000, -4000);

        // 'a' has the largest advance height.
        assert_eq!(vhea.advance_height_max().to_u16(), big_advance);

        // 'a' has outlines highest above its vertical origin.
        assert_eq!(
            vhea.min_top_side_bearing().to_i16(),
            big_v_origin - big_y_max
        );

        // 'a' has outlines lowest below its advance-offset origin.
        assert_eq!(
            vhea.min_bottom_side_bearing().to_i16(),
            big_y_min - (big_v_origin - big_advance as i16)
        );

        // 'a' has outlines lowest below its vertical origin.
        assert_eq!(vhea.y_max_extent().to_i16(), big_v_origin - big_y_min);
    }

    /// End-to-end test that `vmtx` is built correctly.
    #[rstest]
    #[case("glyphs2/Vertical.glyphs")]
    #[case("Vertical.ufo")]
    fn compile_vertical_typesetting_metrics(#[case] source: &str) {
        let result = TestCompile::compile_source(source);
        let font = result.font();
        let vmtx = font.vmtx().expect("should include vertical table");

        // Global *horizontal* metrics of test case.
        let (ascender, descender) = (1234, -567);
        let typo_asc = 2345;

        // Derived default values.
        let notdef_height = (ascender - descender) as u16;
        let notdef_y_max = ascender;

        let default_vert_origin = typo_asc;
        let empty_y_max = 0;

        // Assert that long metrics are correct.
        assert_eq!(
            vmtx.v_metrics()
                .iter()
                .map(|long_metric| (long_metric.advance(), long_metric.side_bearing()))
                .collect::<Vec<_>>(),
            vec![
                // '.notdef', auto-generated: explicit height, default vertical origin.
                (notdef_height, default_vert_origin - notdef_y_max),
                // 'a': explicit height, explicit vertical origin and yMax of 8000.
                (3333, 2500 - 8000),
                // 'b': explicit height, default vertical origin with no outlines.
                (0, default_vert_origin - empty_y_max),
                // 'c': explicit height, default vertical origin with no outlines.
                (2000, default_vert_origin - empty_y_max)
            ]
        );

        // Assert that accompanying bearing for implicit long metric is correct.
        assert_eq!(
            vmtx.top_side_bearings()
                .iter()
                .map(|value| value.get())
                .collect::<Vec<_>>(),
            vec![
                // 'd': same explicit height as 'c', default vertical origin with no outlines
                default_vert_origin - empty_y_max
            ]
        );
    }

    #[test]
    fn bracket_glyphs() {
        let result = TestCompile::compile_source("glyphs3/LibreFranklin-bracketlayer.glyphs");
        let glyph_data = result.glyphs();
        let glyphs = glyph_data.read();
        assert_eq!(glyphs.len(), 5); // includes NOTDEF

        let yen_gid = result.get_gid("yen");
        let yen_bracket_gid = result.get_gid("yen.BRACKET.varAlt01");
        let peso_gid = result.get_gid("peso");
        let peso_bracket_gid = result.get_gid("peso.BRACKET.varAlt01");

        assert!(
            [yen_gid, yen_bracket_gid, peso_gid, peso_bracket_gid]
                .iter()
                .all(|gid| *gid > GlyphId16::NOTDEF)
        );

        fn get_component_gids(glyph: &glyf::Glyph) -> Vec<GlyphId> {
            match glyph {
                glyf::Glyph::Simple(_) => panic!("not a composite"),
                glyf::Glyph::Composite(g) => g.components().map(|comp| comp.glyph).collect(),
            }
        }

        let yen = glyphs[yen_gid.to_u32() as usize].as_ref().unwrap();
        let yen_bracket = glyphs[yen_bracket_gid.to_u32() as usize].as_ref().unwrap();
        assert_eq!(get_component_gids(yen), [peso_gid]);
        assert_eq!(get_component_gids(yen_bracket), [peso_bracket_gid]);
    }

    // https://glyphsapp.com/learn/switching-shapes#reverse-bracket-layers
    // In ReverseBracketLayers, Aacute's Bold master is a [100<wg] layer and its
    // blank alternate is the design used below 100; in the Mirror file, the
    // same holds for A. Glyphs 3.5 (3532) exports both files the same way:
    // one feature variation substituting both glyphs from 100 upwards, with
    // 'top' anchors at x=10..30 on the default glyph and x=20..40 on the
    // alternate.
    #[rstest]
    #[case::reverse("glyphs3/ReverseBracketLayers.glyphs")]
    #[case::mirror("glyphs3/ReverseBracketLayersMirror.glyphs")]
    fn reverse_bracket_layers(#[case] source: &str) {
        let result = TestCompile::compile_source(source);
        let static_metadata = result.fe_context.static_metadata.get();
        let rules = &static_metadata.variations.as_ref().unwrap().rules;
        assert_eq!(rules.len(), 1);
        let conditions = rules[0]
            .conditions
            .iter()
            .flat_map(|set| set.iter())
            .map(|cond| {
                (
                    cond.axis,
                    cond.min.map(|c| c.to_f64()),
                    cond.max.map(|c| c.to_f64()),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(conditions, [(Tag::new(b"wght"), Some(100.0), Some(150.0))]);
        let mut subs = rules[0]
            .substitutions
            .iter()
            .map(|sub| (sub.replace.as_str(), sub.with.as_str()))
            .collect::<Vec<_>>();
        subs.sort();
        assert_eq!(
            subs,
            [
                ("A", "A.BRACKET.varAlt01"),
                ("Aacute", "Aacute.BRACKET.varAlt01")
            ]
        );

        for (glyph_name, light_x, bold_x) in [
            ("Aacute", 10.0, 30.0),
            ("Aacute.BRACKET.varAlt01", 20.0, 40.0),
        ] {
            let anchors = result
                .fe_context
                .anchors
                .get(&FeWorkIdentifier::Anchor(glyph_name.into()));
            assert_eq!(anchors.anchors.len(), 1);
            let positions = &anchors.anchors[0].positions;
            for (wght, x) in [(0.0, light_x), (1.0, bold_x)] {
                let loc = NormalizedLocation::for_pos(&[("wght", wght)]);
                assert_eq!(
                    positions.get(&loc),
                    Some(&Point::new(x, 700.0)),
                    "{glyph_name}"
                );
            }
        }
    }

    // Glyph B has an alternate layer with blank [] axis rules for each master,
    // stored before the master layer, which also has blank axis rules. Glyphs
    // 3.5 (3532) exports B from the master layers only, without a substitution
    // (checked before the Bcomp composite and the anchors were added). Bcomp
    // then gets no bracket variant either, and takes B's master anchors.
    #[test]
    fn blank_alternate_layers() {
        let result = TestCompile::compile_source("glyphs3/BlankAlternateLayers.glyphs");
        let static_metadata = result.fe_context.static_metadata.get();
        assert!(static_metadata.variations.is_none());
        for name in ["B.BRACKET.varAlt01", "Bcomp.BRACKET.varAlt01"] {
            assert!(result.get_glyph_index(name).is_none(), "{name}");
        }
        let anchors = result
            .fe_context
            .anchors
            .get(&FeWorkIdentifier::Anchor("Bcomp".into()));
        assert_eq!(anchors.anchors.len(), 1);
        for (wght, x) in [(0.0, 100.0), (1.0, 200.0)] {
            let loc = NormalizedLocation::for_pos(&[("wght", wght)]);
            assert_eq!(
                anchors.anchors[0].positions.get(&loc),
                Some(&Point::new(x, 700.0))
            );
        }
    }

    #[test]
    fn glyf_loca_work_waits_for_dynamic_notdef() {
        // https://github.com/googlefonts/fontc/issues/1436
        let mut test = TestCompile::new("static.designspace", |options| options);

        // Check that GlyfLocaWork starts with an unknown dependency, blocking it from running.
        let glyf_loca_job = test
            .workload
            .jobs_pending
            .get(&AnyWorkId::Be(BeWorkIdentifier::Glyf))
            .expect("GlyfLocaWork should exist");
        assert_eq!(
            glyf_loca_job.read_access,
            AnyAccess::Be(Access::Unknown),
            "GlyfLocaWork.read_access should start with Access::Unknown"
        );

        // Run the whole workload hopefully without panics to prove that the dependencies
        // for GlyfLocaWork were correctly updated.
        test.run();

        let completed = test.work_executed.iter().cloned().collect::<HashSet<_>>();

        assert!(completed.contains(&AnyWorkId::Be(BeWorkIdentifier::Glyf)));
        assert!(completed.contains(&AnyWorkId::Be(BeWorkIdentifier::Loca)));
    }

    #[test]
    fn gvar_work_waits_for_dynamic_notdef() {
        // https://github.com/googlefonts/fontc/issues/1436
        let mut test = TestCompile::new("wght_var.designspace", |options| options);

        // GvarWork must start with Access::Unknown so it can't run before the final
        // glyph order is resolved (which may add a synthesized .notdef).
        let gvar_job = test
            .workload
            .jobs_pending
            .get(&AnyWorkId::Be(BeWorkIdentifier::Gvar))
            .expect("GvarWork should exist");
        assert_eq!(
            gvar_job.read_access,
            AnyAccess::Be(Access::Unknown),
            "GvarWork.read_access should start with Access::Unknown"
        );

        // Run the whole workload without panics to prove the dependencies are resolved correctly.
        test.run();

        let completed = test.work_executed.iter().cloned().collect::<HashSet<_>>();
        assert!(completed.contains(&AnyWorkId::Be(BeWorkIdentifier::Gvar)));
    }

    #[test]
    fn component_point_rounding() {
        // if a component of a composite glyph has a non-integer offset,
        // rounding needs to occur before deltas are computed.

        let result = TestCompile::compile_source("glyphs3/ComponentPointRounding.glyphs");
        let deltas =
            result
                .be_context
                .gvar_fragments
                .get(&AnyWorkId::Be(BeWorkIdentifier::GvarFragment(
                    "Reversedzecyr".into(),
                )));

        assert_eq!(deltas.deltas.len(), 2);
        let defaults = deltas.deltas[0].1.as_slice();
        let deltas = deltas.deltas[1].1.as_slice();

        assert_eq!(
            defaults.iter().map(|d| d.x).collect::<Vec<_>>(),
            // 573: xpos of component at default pos
            // 578: advance width of component at default pos
            [573, 0, 578, 0, 0]
        );
        assert_eq!(
            deltas.iter().map(|d| d.x).collect::<Vec<_>>(),
            // important bit: the raw delta pos is 3.5, and we need it rounded
            // down to 3, not up to 4.
            [3, 0, 0, 0, 0]
        )
    }

    fn has_use_my_metrics_flag(font_file: &str, composite_glyph_name: &str) -> bool {
        let result = TestCompile::compile_source(font_file);
        let glyph_data = result.glyphs();
        let glyphs = glyph_data.read();

        let gid = result.get_glyph_index(composite_glyph_name).unwrap();
        let Some(glyf::Glyph::Composite(glyph)) = &glyphs[gid as usize] else {
            panic!(
                "Expected '{}' to be a composite glyph",
                composite_glyph_name
            );
        };

        glyph.components().any(|comp| {
            comp.flags
                .contains(glyf::CompositeGlyphFlags::USE_MY_METRICS)
        })
    }

    #[test]
    fn static_font_sets_use_my_metrics() {
        assert!(
            has_use_my_metrics_flag("glyphs3/StaticComposite.glyphs", "equal"),
            "Static composite glyph should have USE_MY_METRICS set on at least one component"
        );
    }

    #[test]
    fn variable_font_does_not_set_use_my_metrics() {
        assert!(
            !has_use_my_metrics_flag("glyphs3/WghtVarComposite.glyphs", "equal"),
            "Variable composite glyph should NOT have USE_MY_METRICS set on any component"
        );
    }

    /// in a ufo font that has the 'eraseOpenCorners' filter in its lib,
    /// we should... erase open corners.
    #[test]
    fn ufo_with_open_corners() {
        let result = TestCompile::compile_source("OpenCorners.ufo");
        let glyphs = result.glyphs();
        let idx = result.get_glyph_index("ordfeminine").unwrap();
        let glyph_array = glyphs.read();
        let Some(glyf::Glyph::Simple(glyph)) = glyph_array[idx as usize].as_ref() else {
            panic!("not a simple glyph");
        };

        assert_eq!(glyph.num_points(), 3); // instead of the 4 points in the source.
    }

    // Bellota's n, Bold master, cut down to its stem. The corner leaves a spur
    // whose neighbouring segments cross, like an open corner. Glyphs erases
    // open corners before it applies corners but not after, so it keeps the
    // spur. 'plain' is the same outline without the corner, and loses it.
    #[test]
    fn open_corners_not_erased_after_corners() {
        let result =
            TestCompile::compile_source_keeping_overlaps("glyphs3/OpenCornerAfterCorner.glyphs");
        let svg = |name| result.read_ir_glyph(name).default_instance().contours[0].to_svg();
        let host = svg("host");
        assert_eq!(
            host,
            "M165,-1 L152,436 L165,431 L165,388 C164,447 126,498 96,515 L41,464 C67,442 83,406 83,350 L83,-1 L165,-1 Z"
        );
        assert_ne!(svg("plain"), host);
    }

    #[test]
    fn generate_variable_notdef() {
        let result = TestCompile::compile_source("glyphs3/empty_font_needs_variable_notdef.glyphs");
        let ir_notdef = result.fe_context.get_glyph(".notdef");
        assert_eq!(ir_notdef.sources().len(), 2);
        assert_eq!(
            ir_notdef
                .sources()
                .values()
                .map(|inst| inst.height.unwrap_or(0.) as u32)
                .collect::<HashSet<_>>(),
            HashSet::from([1000, 1100])
        );
    }

    #[test]
    fn ufo2ftfilters() {
        let result = TestCompile::compile_source("glyphs3/UfoFilters.glyphs");
        // Flags should be set from source filters
        assert!(result.fe_context.flags.contains(Flags::FLATTEN_COMPONENTS));
        assert!(!result.fe_context.flags.contains(Flags::ERASE_OPEN_CORNERS));
        assert!(result.fe_context.flags.contains(Flags::PROPAGATE_ANCHORS));
        assert!(
            result
                .fe_context
                .flags
                .contains(Flags::DECOMPOSE_TRANSFORMED_COMPONENTS),
            "decomposeTransformedComponents filter in userData should set DECOMPOSE_TRANSFORMED_COMPONENTS flag"
        );
    }

    #[test]
    fn color_base_glyphs() {
        let result = TestCompile::compile_source("glyphs3/COLRv1-gradient.glyphs");
        let colr = result.font().colr().unwrap();
        assert_eq!(
            8,
            colr.base_glyph_list()
                .expect("A base glyph list")
                .expect("A valid base glyph list")
                .base_glyph_paint_records()
                .iter()
                .count()
        );
    }

    #[test]
    fn compile_in_memory() {
        // In memory and no paths
        let result = TestCompile::compile("glyphs3/WghtVar.glyphs", |mut args| {
            args.debug_dir = None;
            args.output_file = None;
            args
        });

        assert_ne!(
            0,
            result.be_context.font.get().len(),
            "We should still produce a font"
        );
        let temp_files = result.temp.path().read_dir().unwrap().collect::<Vec<_>>();
        assert_eq!(
            0,
            temp_files.len(),
            "We still write to disk?!\n{}",
            temp_files
                .iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    // FEA `table` block overrides: verify that explicit values in FEA win over
    // fontinfo-derived values for head, hhea, and OS/2 tables.

    #[test]
    fn fea_table_overrides_head() {
        let result = TestCompile::compile_source("FeaTableOverrides.ufo");
        let head = result.font().head().unwrap();
        // FEA says FontRevision 2.5; fontinfo says versionMajor=1 versionMinor=0
        assert_eq!(
            write_fonts::types::Fixed::from_f64(2.5),
            head.font_revision()
        );
    }

    #[test]
    fn fea_table_overrides_hhea() {
        let result = TestCompile::compile_source("FeaTableOverrides.ufo");
        let hhea = result.font().hhea().unwrap();
        // FEA: Ascender 950, Descender -250, LineGap 0, CaretOffset 20
        // fontinfo: 800, -200, 0, (default)
        assert_eq!(write_fonts::types::FWord::new(950), hhea.ascender());
        assert_eq!(write_fonts::types::FWord::new(-250), hhea.descender());
        assert_eq!(write_fonts::types::FWord::new(0), hhea.line_gap());
        assert_eq!(20, hhea.caret_offset());
    }

    #[test]
    fn fea_table_overrides_os2() {
        let result = TestCompile::compile_source("FeaTableOverrides.ufo");
        let os2 = result.font().os2().unwrap();
        // FEA: FSType 0, TypoAscender 950, TypoDescender -250, TypoLineGap 0,
        //      winAscent 1100, winDescent 250, WeightClass 700
        // fontinfo: FSType 4 (bit 2), TypoAscender 800, TypoDescender -200,
        //           TypoLineGap 200, winAscent 1000, winDescent 200, WeightClass 400
        assert_eq!(0, os2.fs_type());
        assert_eq!(950, os2.s_typo_ascender());
        assert_eq!(-250, os2.s_typo_descender());
        assert_eq!(0, os2.s_typo_line_gap());
        assert_eq!(1100, os2.us_win_ascent());
        assert_eq!(250, os2.us_win_descent());
        assert_eq!(700, os2.us_weight_class());
    }

    fn gpos_feature_tags(font: &FontRef) -> Vec<Tag> {
        let gpos = font.gpos().unwrap();
        let feature_list = gpos.feature_list().unwrap();
        feature_list
            .feature_records()
            .iter()
            .map(|r| r.feature_tag())
            .collect()
    }

    // The FeatureWriters*.glyphs fixtures below share the same glyph content (an
    // A/V kern pair, a base+combining-mark pair, and a glyph with a ligature
    // caret) and differ only in the featureWriters userData key. This keyless
    // control proves the fixture *does* produce kern, mark, GDEF glyph classes
    // and a ligature caret list, so the suppression asserted by the other tests
    // is not vacuous.
    #[test]
    fn feature_writers_absent_generates_defaults() {
        let compile = TestCompile::compile_source("glyphs3/FeatureWritersDefault.glyphs");
        let font = compile.font();
        let tags = gpos_feature_tags(&font);
        assert!(tags.contains(&Tag::new(b"kern")), "{tags:?}");
        assert!(tags.contains(&Tag::new(b"mark")), "{tags:?}");

        let gdef = font.gdef().unwrap();
        let classdef = gdef.glyph_class_def().unwrap().unwrap();
        let gravecomb = compile.get_gid("gravecomb");
        assert_eq!(
            classdef.get(gravecomb),
            GlyphClassDef::Mark as u32,
            "the combining mark should get GDEF class Mark"
        );
        assert!(
            gdef.lig_caret_list().is_some(),
            "GdefFeatureWriter should emit a ligature caret list"
        );
    }

    // An empty featureWriters list disables every automatic feature: no kern,
    // no mark, no GDEF.
    #[test]
    fn feature_writers_empty_list_disables_everything() {
        let compile = TestCompile::compile_source("glyphs3/FeatureWritersEmpty.glyphs");
        let font = compile.font();
        assert!(font.gpos().is_err(), "expected no GPOS");
        assert!(font.gdef().is_err(), "expected no GDEF");
    }

    // NotoMusic shape read from .glyphs font userData: Curs(append), Kern(append),
    // Mark(skip), Gdef omitted. The cursive feature is generated from the font's
    // entry/exit anchors alongside kern.
    #[test]
    fn feature_writers_curs_from_glyphs_user_data() {
        let compile = TestCompile::compile_source("glyphs3/FeatureWritersCurs.glyphs");
        let font = compile.font();
        let tags = gpos_feature_tags(&font);
        assert!(tags.contains(&Tag::new(b"curs")), "{tags:?}");
        assert!(tags.contains(&Tag::new(b"kern")), "{tags:?}");
    }

    // OpenSans shape: KernFeatureWriter(append) with a manual `feature kern`
    // block that has no insertion marker (the key lives in the default master
    // UFO lib). In skip mode fontc drops the source-derived kern; append keeps
    // it and lands its lookup after the manual one. Here the manual block emits
    // lookup 0 (bar/plus) and the generated kern emits lookup 1 (bar/bar).
    #[test]
    fn feature_writers_kern_append_keeps_source_kerning() {
        let compile = TestCompile::compile_source("fw_append.designspace");
        let font = compile.font();
        let gpos = font.gpos().unwrap();
        assert_eq!(
            gpos.lookup_list().unwrap().lookup_count(),
            2,
            "manual plus appended source kern lookups"
        );
        let feature_list = gpos.feature_list().unwrap();
        let appended = feature_list.feature_records().iter().any(|r| {
            r.feature_tag() == Tag::new(b"kern")
                && r.feature(feature_list.offset_data())
                    .unwrap()
                    .lookup_list_indices()
                    .iter()
                    .any(|i| i.get() == 1)
        });
        assert!(
            appended,
            "the source-derived kern lookup should be appended to the kern feature"
        );
    }

    fn compile_cff(source: &str) -> TestCompile {
        TestCompile::compile(source, |mut options| {
            // what --flavor otf sets: CFF output, and decomposition since
            // CFF has no composite glyphs
            options.flags |= Flags::CFF_OUTLINES | Flags::DECOMPOSE_COMPONENTS;
            options
        })
    }

    #[test]
    fn cff_flavor_produces_a_cff_font() {
        use write_fonts::types::Version16Dot16;

        let result = compile_cff("static.designspace");
        let font = result.font();

        // PostScript flavor: OTTO magic, CFF table, no TrueType outline tables
        assert!(font.table_data(Tag::new(b"CFF ")).is_some());
        assert!(font.table_data(Tag::new(b"glyf")).is_none());
        assert!(font.table_data(Tag::new(b"loca")).is_none());
        assert!(font.table_data(Tag::new(b"gvar")).is_none());
        assert_eq!(font.maxp().unwrap().version(), Version16Dot16::VERSION_0_5);
        assert_eq!(font.post().unwrap().version(), Version16Dot16::VERSION_3_0);
        assert_eq!(font.head().unwrap().index_to_loc_format(), 0);

        // the CFF parses, and its charset matches the glyph order
        let cff =
            write_fonts::read::tables::cff::Cff::read(font.table_data(Tag::new(b"CFF ")).unwrap())
                .unwrap();
        let cff_font =
            write_fonts::read::ps::cff::CffFontRef::new_cff(cff.offset_data().as_bytes(), 0, None)
                .unwrap();
        assert_eq!(
            cff_font.charstrings().count() as usize,
            font.maxp().unwrap().num_glyphs() as usize
        );
        let charset = cff_font.charset().unwrap();
        let names: Vec<_> = (0..cff_font.charstrings().count())
            .map(|gid| {
                let sid = charset.string_id(GlyphId::new(gid)).unwrap();
                String::from_utf8(cff_font.string(sid).unwrap().to_vec()).unwrap()
            })
            .collect();
        assert_eq!(names, [".notdef", "space", "bar", "plus", "element_of"]);

        // This source has no .notdef of its own, so fontir synthesizes one;
        // like ufo2ft's stub it draws each box's closing line explicitly, and
        // these are the bytes fontmake emits for it (four hlineto/vlineto
        // arguments per box, not three).
        assert_eq!(
            cff_font.charstrings().get(0).unwrap(),
            [
                0xbd, 0xfb, 0x5c, 0x15, 0xf8, 0x24, 0xfa, 0x7c, 0xfc, 0x24, 0xfe, 0x7c, 0x06, 0xbd,
                0xbd, 0x15, 0xfa, 0x18, 0xf7, 0xc0, 0xfe, 0x18, 0xfb, 0xc0, 0x07, 0x0e,
            ]
        );
    }

    #[test]
    fn cff_flavor_glyphs_have_outlines_and_widths() {
        let result = compile_cff("static.designspace");
        let font = result.font();

        // skrifa can scale the CFF outlines, and non-empty glyphs draw
        use skrifa::{
            MetadataProvider,
            instance::{LocationRef, Size},
            outline::{DrawSettings, OutlinePen},
        };

        #[derive(Default)]
        struct CountingPen(usize);
        impl OutlinePen for CountingPen {
            fn move_to(&mut self, _x: f32, _y: f32) {
                self.0 += 1;
            }
            fn line_to(&mut self, _x: f32, _y: f32) {
                self.0 += 1;
            }
            fn quad_to(&mut self, _x0: f32, _y0: f32, _x: f32, _y: f32) {
                self.0 += 1;
            }
            fn curve_to(&mut self, _x0: f32, _y0: f32, _x1: f32, _y1: f32, _x: f32, _y: f32) {
                self.0 += 1;
            }
            fn close(&mut self) {}
        }

        let outlines = font.outline_glyphs();
        let mut pen = CountingPen::default();
        for gid in 0..font.maxp().unwrap().num_glyphs() {
            let glyph = outlines.get(GlyphId::new(gid as u32)).unwrap();
            glyph
                .draw(
                    DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                    &mut pen,
                )
                .unwrap();
        }
        assert!(pen.0 > 0, "at least one CFF glyph should have an outline");
    }

    /// VORG is a CFF-only table: ufo2ft lists it only in `OutlineOTFCompiler.tables`
    /// and only writes it when the font is vertical.
    ///
    /// Expectations checked against `fontmake -o otf --keep-overlaps --optimize-cff 1
    /// Vertical.ufo`: defaultVertOriginY 2345 (the OS/2 typo ascender, used by
    /// .notdef/b/c/d) and one record, 'a' -> 2500.
    #[rstest]
    #[case("glyphs2/Vertical.glyphs")]
    #[case("Vertical.ufo")]
    fn cff_flavor_builds_vorg(#[case] source: &str) {
        let result = compile_cff(source);
        let font = result.font();
        let vorg = font.vorg().expect("vertical CFF font should have VORG");

        assert_eq!(vorg.default_vert_origin_y(), 2345);
        assert_eq!(
            vorg.vert_origin_y_metrics()
                .iter()
                .map(|m| (m.glyph_index(), m.vert_origin_y()))
                .collect::<Vec<_>>(),
            vec![(result.get_gid("a"), 2500)]
        );
    }

    /// A CFF flavored vertical font has a VORG, and fontTools reads the vertical
    /// origins back out of it to give VVAR a `VOrgMap` — which also costs it the
    /// direct VarStore, since that has room for one row per glyph and this needs
    /// two. Compare `compile_vvar_single_model_direct_varstore`, which is the
    /// same source in the default flavor and does take the direct store.
    ///
    /// <https://github.com/fonttools/fonttools/blob/03a3c8ed/Lib/fontTools/varLib/__init__.py#L607-L609>
    #[test]
    fn cff_flavor_vvar_maps_vertical_origins() {
        let result = compile_cff("HVVAR/SingleModel_Direct/SingleModelDirect.designspace");
        let font = result.font();
        let vvar = font.vvar().unwrap();

        let varstore = vvar.item_variation_store().unwrap();
        let vardata = varstore.item_variation_data().get(0).unwrap().unwrap();
        // 50 is the advance height delta the glyf flavor already had; 20 is new,
        // the letters' vertical origin going 880 -> 900. The marks have no
        // vertical origin of their own, so they follow the typo ascender, which
        // doesn't vary, and stay on the zero row.
        assert_eq!(vec![vec![0], vec![20], vec![50]], delta_sets(&vardata));

        assert!(
            vvar.advance_height_mapping().is_some(),
            "a VOrgMap forces the indirect store, so advances need a map too"
        );
        let Some(Ok(vorg_map)) = vvar.v_org_mapping() else {
            panic!("a CFF flavored vertical font should have a VOrgMap");
        };
        let inner = |name: &str| vorg_map.get(result.get_gid(name).to_u32()).unwrap().inner;
        assert_eq!((inner("A"), inner("acutecomb")), (1, 0));
    }

    /// The same source in the default (glyf) flavor has no VORG, so no VOrgMap.
    #[test]
    fn ttf_flavor_vvar_does_not_map_vertical_origins() {
        let result =
            TestCompile::compile_source("HVVAR/SingleModel_Direct/SingleModelDirect.designspace");
        let font = result.font();
        assert!(font.vvar().unwrap().v_org_mapping().is_none());
    }

    /// The same source in the default (glyf) flavor gets no VORG at all.
    #[test]
    fn ttf_flavor_has_no_vorg() {
        let result = TestCompile::compile_source("Vertical.ufo");
        let font = result.font();
        assert!(font.vhea().is_ok(), "should still be a vertical font");
        assert!(font.table_data(Tag::new(b"VORG")).is_none());
    }

    /// ... and neither does a CFF font that isn't vertical.
    #[test]
    fn cff_flavor_without_vertical_metrics_has_no_vorg() {
        let result = compile_cff("static.designspace");
        let font = result.font();
        assert!(font.vhea().is_err(), "should not be a vertical font");
        assert!(font.table_data(Tag::new(b"VORG")).is_none());
    }

    // ---- --instance: pinning a variable source at one location ----

    fn compile_instance(source: &str, instance: &str) -> TestCompile {
        TestCompile::compile(source, |mut options| {
            options.instance = Some(instance.parse().unwrap());
            options
        })
    }

    fn compile_cff_instance(source: &str, instance: &str) -> TestCompile {
        TestCompile::compile(source, |mut options| {
            // what --flavor otf --instance sets
            options.flags |= Flags::CFF_OUTLINES | Flags::DECOMPOSE_COMPONENTS;
            options.instance = Some(instance.parse().unwrap());
            options.output_file = options.output_file.map(|path| path.with_extension("otf"));
            options
        })
    }

    // ---- a static font loses its overlaps, like fontmake's static builds ----

    /// Compile `source` (at `instance`, if any) the way the command line would,
    /// optionally with `--flavor otf` and `--keep-overlaps`.
    fn compile_static(
        source: &str,
        instance: Option<&str>,
        cff: bool,
        keep_overlaps: bool,
    ) -> TestCompile {
        TestCompile::compile(source, |mut options| {
            options.flags.set(Flags::REMOVE_OVERLAPS, !keep_overlaps);
            if cff {
                options.flags |= Flags::CFF_OUTLINES | Flags::DECOMPOSE_COMPONENTS;
                options.output_file = options.output_file.map(|path| path.with_extension("otf"));
            }
            options.instance = instance.map(|i| i.parse().unwrap());
            options
        })
    }

    /// How many contours `name` draws in the compiled font.
    fn contours_drawn(result: &TestCompile, name: &str) -> usize {
        use skrifa::{instance::LocationRef, outline::OutlinePen};

        #[derive(Default)]
        struct ContourCount(usize);
        impl OutlinePen for ContourCount {
            fn move_to(&mut self, _x: f32, _y: f32) {
                self.0 += 1;
            }
            fn line_to(&mut self, _x: f32, _y: f32) {}
            fn quad_to(&mut self, _x0: f32, _y0: f32, _x: f32, _y: f32) {}
            fn curve_to(&mut self, _x0: f32, _y0: f32, _x1: f32, _y1: f32, _x: f32, _y: f32) {}
            fn close(&mut self) {}
        }

        let font = result.font();
        let mut pen = ContourCount::default();
        font.outline_glyphs()
            .get(result.get_gid(name).into())
            .unwrap()
            .draw(
                DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                &mut pen,
            )
            .unwrap();
        pen.0
    }

    /// `plus` is two overlapping bars; their union is a 12-sided cross.
    fn assert_plus_is_one_cross(result: &TestCompile) {
        let plus = result.read_ir_glyph("plus");
        let contours = &plus.default_instance().contours;
        assert_eq!(contours.len(), 1, "{contours:?}");
        // 12 sides, the last of them the explicit closing line
        assert_eq!(contours[0].segments().count(), 12, "{contours:?}");
        assert_eq!(contours_drawn(result, "plus"), 1);
    }

    /// Like ufo2ft, a composite's components are left to overlap in a
    /// TrueType font: there are no contours to union.
    fn assert_plusplus_is_still_a_composite(result: &TestCompile) {
        let glyphs = result.glyphs();
        let Some(glyf::Glyph::Composite(plusplus)) =
            &glyphs.read()[result.get_gid("plusplus").to_u32() as usize]
        else {
            panic!("plusplus should stay a composite");
        };
        assert_eq!(plusplus.components().count(), 2);
    }

    #[test]
    fn an_instance_has_its_overlaps_removed() {
        let result = compile_static(
            "glyphs3/WghtVar_Overlaps.glyphs",
            Some("wght=550"),
            false,
            false,
        );
        assert_plus_is_one_cross(&result);
        assert_plusplus_is_still_a_composite(&result);
    }

    #[test]
    fn a_cff_instance_has_its_overlaps_removed_after_decomposition() {
        let result = compile_static(
            "glyphs3/WghtVar_Overlaps.glyphs",
            Some("wght=550"),
            true,
            false,
        );
        assert_plus_is_one_cross(&result);
        // decomposed first, so its two crosses are unioned too
        assert_eq!(contours_drawn(&result, "plusplus"), 1);
    }

    #[test]
    fn a_single_master_source_has_its_overlaps_removed() {
        let result = compile_static("glyphs3/Static_Overlaps.glyphs", None, false, false);
        assert_plus_is_one_cross(&result);
        assert_plusplus_is_still_a_composite(&result);

        let result = compile_static("glyphs3/Static_Overlaps.glyphs", None, true, false);
        assert_plus_is_one_cross(&result);
        assert_eq!(contours_drawn(&result, "plusplus"), 1);
    }

    #[test]
    fn a_single_master_source_keeps_its_overlaps_if_asked() {
        for cff in [false, true] {
            let result = compile_static("glyphs3/Static_Overlaps.glyphs", None, cff, true);
            assert_eq!(
                result
                    .read_ir_glyph("plus")
                    .default_instance()
                    .contours
                    .len(),
                2
            );
            assert_eq!(contours_drawn(&result, "plus"), 2);
        }
    }

    #[test]
    fn overlaps_are_removed_by_default() {
        // a library caller gets what the command line does
        let result = TestCompile::compile_source("glyphs3/Static_Overlaps.glyphs");
        assert_plus_is_one_cross(&result);
    }

    #[test]
    fn an_instance_keeps_its_overlaps_if_asked() {
        let result = compile_static(
            "glyphs3/WghtVar_Overlaps.glyphs",
            Some("wght=550"),
            false,
            true,
        );
        assert_eq!(
            result
                .read_ir_glyph("plus")
                .default_instance()
                .contours
                .len(),
            2
        );
        assert_eq!(contours_drawn(&result, "plus"), 2);
    }

    #[test]
    fn a_variable_font_keeps_its_overlaps() {
        // REMOVE_OVERLAPS is on by default
        let result = TestCompile::compile_source("glyphs3/WghtVar_Overlaps.glyphs");
        let plus = result.read_ir_glyph("plus");
        assert_eq!(plus.sources().len(), 2);
        for instance in plus.sources().values() {
            assert_eq!(instance.contours.len(), 2);
        }
    }

    fn table_tags(font: &FontRef) -> Vec<Tag> {
        font.table_directory
            .table_records()
            .iter()
            .map(|tr| tr.tag())
            .collect()
    }

    /// Every glyph ends up with exactly one source, keyed by the source's own
    /// default location, holding the interpolated outline.
    ///
    /// wght 400..700, so `--instance wght=550` is normalized 0.5, and `plus`
    /// interpolates 557/572 -> 564.5 and (314,595)/(339,596) -> (326.5, 595.5).
    /// Unrounded: rounding here would feed cu2qu different numbers.
    #[test]
    fn instance_pins_every_glyph_to_one_location() {
        let result = compile_instance("wght_var.designspace", "wght=550");

        let static_metadata = result.fe_context.static_metadata.get();
        let default_location = static_metadata.default_location();
        assert_eq!(
            default_location,
            &NormalizedLocation::for_pos(&[("wght", 0.0)])
        );

        for name in ["plus", "bar"] {
            let glyph = result.fe_context.get_glyph(name);
            assert_eq!(
                glyph.sources().keys().collect::<Vec<_>>(),
                vec![default_location],
                "{name}"
            );
        }

        let plus = result.fe_context.get_glyph("plus");
        let instance = plus.default_instance();
        assert_eq!(instance.width, 564.5);
        let point_at = |i: usize| instance.contours[0].elements()[i];
        assert_eq!(
            format!("{:?}", point_at(6)),
            format!("{:?}", kurbo::PathEl::LineTo(Point::new(326.5, 595.5)))
        );
    }

    /// `bar` has a sparse master at wght 600 that `plus` doesn't, so it
    /// interpolates from its own three locations, not the font's two.
    #[test]
    fn instance_interpolates_a_sparse_glyph_from_its_own_masters() {
        // normalized 2/3, between the 600 layer and Bold
        let result = compile_instance("wght_var.designspace", "wght=600");
        let bar = result.fe_context.get_glyph("bar");
        assert_eq!(bar.sources().len(), 1);
        // exactly the {600} layer, which is only reachable with a 3-master model
        assert_eq!(bar.default_instance().width, 540.0);
    }

    /// A non-exporting glyph the pin cannot interpolate is emptied, not fatal.
    ///
    /// `hyphen` there is `export = 0` with four points at Regular and none at
    /// Bold, which is a thing sources really do: the glyph never reaches the
    /// font, so nothing ever asked it to interpolate. The variable build
    /// doesn't notice — `GlyphOrderWork` drops it long before deltas — and the
    /// static build must not be the one place it becomes an error.
    #[test]
    fn instance_empties_an_incompatible_non_exporting_glyph() {
        let result = compile_instance("glyphs3/WghtVar_NoExportIncompatible.glyphs", "wght=550");

        // emptied, ufo2ft-style: not the default master, which is 4 points at 600
        let hyphen = result.fe_context.get_glyph("hyphen");
        assert_eq!(hyphen.sources().len(), 1);
        assert!(hyphen.default_instance().contours.is_empty(), "{hyphen:?}");
        assert_eq!(hyphen.default_instance().width, 0.0);

        // and still dropped from the font, exactly as when it interpolates
        assert!(!result.contains_glyph("hyphen"));
        assert!(result.contains_glyph("manual-component"));
    }

    /// No axes means no fvar/gvar/avar/STAT/HVAR/MVAR, by every backend's own
    /// `axes.is_empty()` gate.
    #[test]
    fn instance_has_no_variable_tables() {
        let variable = TestCompile::compile_source("wght_var.designspace");
        let variable_tags = table_tags(&variable.font());
        for tag in [
            Tag::new(b"HVAR"),
            Tag::new(b"MVAR"),
            Tag::new(b"STAT"),
            Tag::new(b"fvar"),
            Tag::new(b"gvar"),
        ] {
            assert!(variable_tags.contains(&tag), "{tag} in the variable font");
        }

        let result = compile_instance("wght_var.designspace", "wght=550");
        assert_eq!(
            table_tags(&result.font()),
            vec![
                Tag::new(b"GPOS"),
                Tag::new(b"GSUB"),
                Tag::new(b"OS/2"),
                Tag::new(b"cmap"),
                Tag::new(b"glyf"),
                Tag::new(b"head"),
                Tag::new(b"hhea"),
                Tag::new(b"hmtx"),
                Tag::new(b"loca"),
                Tag::new(b"maxp"),
                Tag::new(b"name"),
                Tag::new(b"post"),
            ]
        );
    }

    /// The name records fvar and STAT would have referenced go with them.
    #[test]
    fn instance_prunes_the_names_only_fvar_and_stat_used() {
        let variable = TestCompile::compile_source("wght_var.designspace");
        let names = variable.font().name().unwrap();
        let minted: Vec<_> = names
            .name_record()
            .iter()
            .filter(|record| record.name_id().to_u16() > 255)
            .map(|record| {
                record
                    .string(names.string_data())
                    .unwrap()
                    .chars()
                    .collect::<String>()
            })
            .collect();
        assert_eq!(
            minted,
            ["Weight", "Bold"],
            "axis label, instance style name"
        );

        let result = compile_instance("wght_var.designspace", "wght=550");
        let names = result.font().name().unwrap();
        assert!(
            names
                .name_record()
                .iter()
                .all(|record| record.name_id().to_u16() <= 255),
            "{:?}",
            names
                .name_record()
                .iter()
                .map(|r| r.name_id())
                .collect::<Vec<_>>()
        );
        // and the ones the source gave us are untouched
        assert_eq!(
            names
                .name_record()
                .iter()
                .find(|record| record.name_id() == NameId::FAMILY_NAME)
                .map(|record| record
                    .string(names.string_data())
                    .unwrap()
                    .chars()
                    .collect::<String>()),
            Some("Wght Var".to_string())
        );
    }

    /// Pinning at the default master must be the same font as compiling that
    /// master on its own — the whole design is "make the IR look static".
    ///
    /// Three tables are exempt. `head` carries the modification time and the
    /// checksum adjustment, neither of which is about instancing. `OS/2` and
    /// `post` carry the fields where an interpolated instance is
    /// *deliberately* not its master: fontmake hands every instance to
    /// glyphsLib's `apply_instance_data_to_ufo`, which merges PANOSE across
    /// the masters (this fixture's disagree, so the instance gets none) and
    /// defaults `fsType` and the underline position to Glyphs.app's values
    /// rather than ufo2ft's. Those three fields are asserted instead; every
    /// other field of both tables is covered by the ttx_diff oracle.
    #[test]
    fn instance_at_the_default_is_the_default_master_compiled_alone() {
        let pinned = compile_instance("wght_var.designspace", "wght=400");
        let alone = TestCompile::compile_source("WghtVar-Regular.ufo");

        let (pinned, alone) = (pinned.font(), alone.font());
        assert_eq!(table_tags(&pinned), table_tags(&alone));
        for tag in table_tags(&pinned) {
            if [Tag::new(b"head"), Tag::new(b"OS/2"), Tag::new(b"post")].contains(&tag) {
                continue;
            }
            assert_eq!(
                pinned.table_data(tag).map(|d| d.as_bytes().to_vec()),
                alone.table_data(tag).map(|d| d.as_bytes().to_vec()),
                "{tag}"
            );
        }

        let (pinned_os2, alone_os2) = (pinned.os2().unwrap(), alone.os2().unwrap());
        assert_eq!(
            (alone_os2.fs_type(), pinned_os2.fs_type()),
            (1 << 2, 1 << 3)
        );
        assert_eq!(
            (alone_os2.panose_10(), pinned_os2.panose_10()),
            (
                [2u8, 11, 5, 2, 4, 5, 4, 2, 2, 4].as_slice(),
                [0u8; 10].as_slice()
            ),
            "the masters' PANOSE disagree, so the instance has none"
        );
        assert_eq!(
            (
                alone.post().unwrap().underline_position().to_i16(),
                pinned.post().unwrap().underline_position().to_i16()
            ),
            (-75, -100)
        );
    }

    /// Every name record of a pinned font, by id.
    fn name_records(font: &FontRef) -> Vec<(u16, String)> {
        let names = font.name().unwrap();
        let mut records: Vec<_> = names
            .name_record()
            .iter()
            .map(|record| {
                (
                    record.name_id().to_u16(),
                    record
                        .string(names.string_data())
                        .unwrap()
                        .chars()
                        .collect::<String>(),
                )
            })
            .collect();
        records.sort();
        records
    }

    /// A pinned instance is named for the instance, not for the family.
    ///
    /// The strings are `fontmake -m wght_var.designspace -i 'Wght Var Bold'
    /// --keep-overlaps -o ttf`'s, read out of the ttf it produced (fontmake
    /// 3.12.1). Name id 5 is the one place fontc deliberately differs: it
    /// stamps its own version on, and ttx_diff normalises that away.
    ///
    /// This instance states `stylemapstylename="bold"`, so ids 1 and 2 come
    /// from the `<instance>` rather than from the RIBBI fallback, and 16/17 are
    /// dropped for matching 1/2. `usWeightClass` is the pin's user coordinate
    /// truncated, `fsSelection` bit 5 and `macStyle` bit 0 are the style
    /// linking, and `fsType` 8 is glyphsLib's instance default.
    #[test]
    fn instance_names_a_style_linked_instance_like_fontmake() {
        let result = compile_instance("wght_var.designspace", "wght=700");
        let font = result.font();

        assert_eq!(
            name_records(&font)
                .into_iter()
                .filter(|(id, _)| *id != 5)
                .collect::<Vec<_>>(),
            vec![
                (1, "Wght Var".to_string()),
                (2, "Bold".to_string()),
                (3, "0.000;    ;WghtVar-Bold".to_string()),
                (4, "Wght Var Bold".to_string()),
                (6, "WghtVar-Bold".to_string()),
            ]
        );
        let os2 = font.os2().unwrap();
        assert_eq!(os2.us_weight_class(), 700);
        assert_eq!(os2.us_width_class(), 5);
        assert_eq!(os2.fs_selection().bits(), 0b100000);
        assert_eq!(os2.fs_type(), 8);
        assert_eq!(font.head().unwrap().mac_style().bits(), 0b1);
    }

    /// A non-RIBBI style name with no style linking takes ufo2ft's fallback.
    ///
    /// Ids 1 and 2 are `styleMapFamilyNameFallback` and
    /// `styleMapStyleNameFallback`: "Foo" is not one of the four, so id 2 is
    /// "Regular" and id 1 gains the style as a suffix — which makes 1 and 2
    /// differ from 16 and 17, so all four are emitted.
    ///
    /// Strings from `fontmake -i 'Wght Var Foo' --keep-overlaps -o ttf` on a
    /// scratch copy of `wght_var.designspace` carrying this fixture's
    /// `<instance stylename="Foo">` with the `name` and `familyname`
    /// attributes fontmake's `-i` needs to select it (fontmake 3.12.1).
    #[test]
    fn instance_names_a_non_ribbi_instance_like_fontmake() {
        let result = compile_instance("wght_var_instance_stylename.designspace", "Foo");

        assert_eq!(
            name_records(&result.font())
                .into_iter()
                .filter(|(id, _)| *id != 5)
                .collect::<Vec<_>>(),
            vec![
                (1, "Wght Var Foo".to_string()),
                (2, "Regular".to_string()),
                (3, "0.000;    ;WghtVar-Foo".to_string()),
                (4, "Wght Var Foo".to_string()),
                (6, "WghtVar-Foo".to_string()),
                (16, "Wght Var".to_string()),
                (17, "Foo".to_string()),
            ]
        );
    }

    /// The pinned instance's *own* custom parameters win over the masters'.
    ///
    /// glyphsLib's `apply_instance_data_to_ufo` replays them onto the
    /// interpolated UFO after interpolation, so each one overwrites whatever
    /// came out of the model. The fixture's Regular instance states one of
    /// each kind: `panose` (OS/2), `meta Table`, `typoAscender` (a global
    /// metric), `Don't use Production Names` and `Name Table Entry`, plus the
    /// `familyNames`, `preferredFamilyNames` and `styleMapStyleNames`
    /// properties, which is where a Glyphs 3 file keeps an instance's names.
    #[test]
    fn instance_applies_its_own_custom_parameters() {
        let result = compile_instance("glyphs3/InstanceCustomParameters.glyphs", "wght=400");
        let font = result.font();

        let os2 = font.os2().unwrap();
        assert_eq!(
            os2.panose_10(),
            [2u8, 11, 5, 2, 4, 5, 4, 2, 2, 4].as_slice(),
            "the instance's own PANOSE, not the merge across masters"
        );
        assert_eq!(os2.s_typo_ascender(), 1234);
        assert!(
            table_tags(&font).contains(&Tag::new(b"meta")),
            "the instance's `meta Table` parameter builds a meta table"
        );

        // English/Windows only: the fixture also carries a Spanish family name
        let names = font.name().unwrap();
        let get = |id: u16| {
            names
                .name_record()
                .iter()
                .find(|record| record.name_id().to_u16() == id && record.language_id() == 0x409)
                .map(|record| {
                    record
                        .string(names.string_data())
                        .unwrap()
                        .chars()
                        .collect::<String>()
                })
        };
        // `Name Table Entry`, which nothing else would produce
        assert_eq!(get(25), Some("WghtVarRoman".to_string()));
        // 16 <- preferredFamilyNames, 17 <- the style name, 2 <- the non-RIBBI
        // styleMapStyleNames verbatim, 1 <- glyphsLib's style-linked family name
        // built from the instance's own `familyNames`
        assert_eq!(get(16), Some("WghtVar Preferred".to_string()));
        assert_eq!(get(17), Some("Regular".to_string()));
        assert_eq!(get(2), Some("Black".to_string()));
        assert_eq!(get(1), Some("WghtVar Narrow".to_string()));
        // a non-RIBBI style map style earns no RIBBI bit at all
        assert_eq!(os2.fs_selection().bits() & 0b100_0011, 0);
        assert_eq!(font.head().unwrap().mac_style().bits(), 0);
    }

    /// A .glyphs v3 source, where the axis is real and declared.
    #[test]
    fn instance_of_glyphs3() {
        let result = compile_instance("glyphs3/WghtVar.glyphs", "wght=550");

        assert!(
            result.fe_context.static_metadata.get().axes.is_empty(),
            "pinned metadata is static"
        );
        // space is 200 at Regular and 600 at Bold
        assert_eq!(
            result
                .fe_context
                .get_glyph("space")
                .default_instance()
                .width,
            400.0
        );
        assert!(result.font().table_data(Tag::new(b"fvar")).is_none());
    }

    /// A source can keep an axis that never varies - here a declared `ital` no master
    /// moves along. That is the shape that makes glyph-source keying interesting: the
    /// metadata's default location names both axes even though only `wght` varies, and
    /// the backend looks glyph sources up by exactly that key.
    #[test]
    fn instance_of_glyphs2_with_point_axis() {
        let result = compile_instance("glyphs2/WghtVar_PointAxis.glyphs", "wght=500");

        let static_metadata = result.fe_context.static_metadata.get();
        assert_eq!(
            static_metadata
                .all_source_axes
                .iter()
                .map(|axis| axis.tag)
                .collect::<Vec<_>>(),
            vec![Tag::new(b"wght"), Tag::new(b"ital")],
            "two axes, one of them a point"
        );
        assert!(static_metadata.axes.is_empty());
        assert_eq!(
            static_metadata.default_location(),
            &NormalizedLocation::for_pos(&[("wght", 0.0), ("ital", 0.0)])
        );

        let space = result.fe_context.get_glyph("space");
        assert_eq!(
            space.sources().keys().collect::<Vec<_>>(),
            vec![static_metadata.default_location()],
            "the pinned key has to be the key the backend looks up"
        );
        // 200 at wght 400, 600 at wght 700, pinned at 500 => a third of the way
        assert!(
            (space.default_instance().width - (200.0 + 400.0 / 3.0)).abs() < 1e-9,
            "{}",
            space.default_instance().width
        );
        assert!(result.font().table_data(Tag::new(b"gvar")).is_none());
    }

    /// Kerning collapses to one instance at the pin, with the default master's
    /// groups, and a pair one master states only by class still resolves
    /// through the cascade rather than contributing zero.
    #[test]
    fn instance_pins_kerning_to_one_location() {
        let result = compile_instance("glyphs3/WghtVar.glyphs", "wght=550");

        let default_location = result
            .fe_context
            .static_metadata
            .get()
            .default_location()
            .clone();
        let locations = result.fe_context.kerning_locations.get();
        assert_eq!(
            locations.locations.iter().collect::<Vec<_>>(),
            vec![&default_location],
            "one location, and it is the pin"
        );

        let kerning = result
            .fe_context
            .kerning_at
            .get(&FeWorkIdentifier::KernInstance(default_location.clone()));
        assert_eq!(kerning.location, default_location);

        let glyph = |name: &str| KernSide::Glyph(GlyphName::from(name));
        let side1 = |name: &str| KernSide::Group(KernGroup::Side1(name.into()));
        let side2 = |name: &str| KernSide::Group(KernGroup::Side2(name.into()));
        let at = |pair: KernPair| kerning.kerns.get(&pair).map(|v| v.into_inner());

        // both masters state these literally: the plain midpoint
        assert_eq!(
            at((glyph("bracketleft"), glyph("bracketright"))),
            Some(-225.0)
        );
        assert_eq!(at((glyph("exclam"), glyph("exclam"))), Some(-230.0));
        assert_eq!(at((glyph("hyphen"), glyph("hyphen"))), Some(-100.0));
        // Regular only: Bold has neither the pair nor a class pair covering it
        assert_eq!(at((glyph("exclam"), glyph("hyphen"))), Some(10.0));
        assert_eq!(at((side1("bracketleft_R"), glyph("exclam"))), Some(-82.5));
        assert_eq!(at((glyph("exclam"), side2("bracketright_L"))), Some(-80.0));
        // Glyphs kern groups are per-glyph, so every master shares a partition
        assert!(
            kerning
                .groups
                .contains_key(&KernGroup::Side1("bracketleft_R".into())),
            "{:?}",
            kerning.groups.keys().collect::<Vec<_>>()
        );
    }

    /// The value a master contributes to a pair is *resolved*, not the raw
    /// plist entry: a pair one master states literally and the other covers
    /// only by class interpolates between the two, and treating the missing
    /// entry as zero would halve it.
    ///
    /// wght 0..1000 default 0, so `--instance wght=500` is normalized 0.5.
    #[test]
    fn instance_kerning_resolves_class_kerning_per_master() {
        let result = compile_instance("PartialKernException.designspace", "wght=500");

        let default_location = result
            .fe_context
            .static_metadata
            .get()
            .default_location()
            .clone();
        let kerning = result
            .fe_context
            .kerning_at
            .get(&FeWorkIdentifier::KernInstance(default_location));

        let glyph = |name: &str| KernSide::Glyph(GlyphName::from(name));
        let side1 = |name: &str| KernSide::Group(KernGroup::Side1(name.into()));
        let side2 = |name: &str| KernSide::Group(KernGroup::Side2(name.into()));
        let at = |pair: KernPair| kerning.kerns.get(&pair).map(|v| v.into_inner());

        // both state it literally
        assert_eq!(
            at((side1("GRK_iotaRight"), side2("GRK_iotaLeft"))),
            Some(55.0)
        );
        assert_eq!(
            at((side1("GRK_iotaRight"), glyph("iotapsilioxia"))),
            Some(25.0)
        );
        // Regular's exception (30) against Bold's class-to-class (50): a naive
        // "missing pair is zero" would say 15
        assert_eq!(
            at((glyph("iotadasiaoxia"), side2("GRK_iotaLeft"))),
            Some(40.0)
        );
        // Regular's class-to-glyph (40) against Bold's class-to-class (50)
        assert_eq!(at((side1("ethi_qhee"), glyph("ca-ethiopic"))), Some(45.0));
        // and the same the other way round: Bold's exception, Regular's class
        assert_eq!(at((glyph("qhwee-ethiopic"), side2("ethi_ca"))), Some(30.0));
        assert_eq!(at((glyph("uoA"), side2("uoRight"))), Some(60.0));
        assert_eq!(at((side1("uoLeft"), glyph("uoX"))), Some(40.0));
        assert_eq!(at((side1("uoLeft"), glyph("uoY"))), Some(40.0));

        // the instance's groups are the default master's, verbatim
        assert_eq!(
            kerning
                .groups
                .get(&KernGroup::Side1("uoLeft".into()))
                .map(|members| members.iter().map(|m| m.as_str()).collect::<Vec<_>>()),
            Some(vec!["uoA", "uoB"])
        );
        assert_eq!(kerning.groups.len(), 6);
    }

    // ---- --instance: feature variation rules become glyph swaps ----

    /// What a pinned glyph draws, how wide it is and what it is made of.
    fn pinned(result: &TestCompile, name: &str) -> (f64, String, Vec<String>) {
        let glyph = result.fe_context.get_glyph(name);
        let instance = glyph.default_instance();
        (
            instance.width,
            instance
                .contours
                .iter()
                .map(|contour| contour.to_svg())
                .collect::<Vec<_>>()
                .join(" "),
            instance
                .components
                .iter()
                .map(|component| component.base.to_string())
                .collect(),
        )
    }

    /// The codepoint -> glyph name map of the compiled font.
    fn cmap_names(result: &TestCompile) -> BTreeMap<u32, String> {
        let font = result.font();
        let charmap = Charmap::new(&font);
        charmap
            .mappings()
            .map(|(codepoint, gid)| {
                (
                    codepoint,
                    result
                        .get_glyph_name(GlyphId16::new(gid.to_u32() as u16))
                        .unwrap()
                        .to_string(),
                )
            })
            .collect()
    }

    /// `dspace_rules/Basic.designspace` substitutes `plus` with `bar` from
    /// Weight 550; 400 is outside that, so both glyphs are simply themselves.
    #[test]
    fn instance_outside_every_rule_range_swaps_nothing() {
        let result = compile_instance("dspace_rules/Basic.designspace", "wght=400");

        // the Regular master's own values, because the pin is on it
        assert_eq!(pinned(&result, "plus").0, 557.0);
        assert_eq!(pinned(&result, "bar").0, 517.0);
        assert_eq!(pinned(&result, "plus").1.matches('L').count(), 12);
        assert_eq!(pinned(&result, "bar").1.matches('L').count(), 4);
    }

    /// Inside the range it is a *swap*, not a replacement: each glyph ends up
    /// drawing the other one, both survive with their own codepoint and GID.
    ///
    /// Weight 550 is the range's own minimum — designspaceLib's condition
    /// bounds are inclusive on both ends — and normalized 0.5 on a 400..700
    /// axis, so `bar` interpolates to 534 and `plus` to 564.5.
    ///
    /// Verified against `fontmake -m Basic.designspace -i --keep-overlaps`:
    /// `glyf`, `cmap` and `hmtx` come out byte-identical.
    #[test]
    fn instance_inside_a_rule_range_swaps_both_glyphs() {
        let result = compile_instance("dspace_rules/Basic.designspace", "wght=550");

        let (width, path, _) = pinned(&result, "plus");
        assert_eq!(width, 534.0, "plus is as wide as bar");
        assert_eq!(
            path, "M222,-234 L312,-234 L312,758.5 L222,758.5 L222,-234 Z",
            "and draws bar"
        );

        let (width, path, _) = pinned(&result, "bar");
        assert_eq!(width, 564.5, "bar is as wide as plus");
        assert_eq!(path.matches('L').count(), 12, "and draws plus: {path}");

        // "The rules mechanism is supposed to swap glyphs, not characters"
        assert_eq!(
            cmap_names(&result),
            BTreeMap::from([(0x2b, "plus".to_string()), (0x7c, "bar".to_string())])
        );
        assert!(result.contains_glyph("plus") && result.contains_glyph("bar"));
        assert_eq!(
            result
                .fe_context
                .glyph_order
                .get()
                .names()
                .collect::<Vec<_>>(),
            compile_instance("dspace_rules/Basic.designspace", "wght=400")
                .fe_context
                .glyph_order
                .get()
                .names()
                .collect::<Vec<_>>(),
            "a swap never touches glyph order"
        );
    }

    /// Two rules firing at once chain as *sequential swaps on live state*:
    /// `A -> B` then `B -> C` is the 3-cycle in which A takes B's drawing, B
    /// takes C's and C takes A's. Resolving the chain to `A -> C` first would
    /// give A the 550-wide drawing instead of the 450-wide one.
    ///
    /// Numbers measured from `fontmake -m Chain.designspace -i`, which puts
    /// `A 450/250, B 550/350, C 350/150` in the instance UFO; the pre-rule
    /// interpolation is `A 350/150, B 450/250, C 550/350`.
    #[test]
    fn instance_chains_two_rules_into_a_three_cycle() {
        let before = compile_instance("dspace_rules/Chain.designspace", "wght=450");
        let after = compile_instance("dspace_rules/Chain.designspace", "wght=550");

        let top = |result: &TestCompile, name: &str| {
            let (width, path, _) = pinned(result, name);
            (width, path)
        };
        assert_eq!(
            top(&after, "A"),
            (450.0, "M0,0 L100,0 L100,250 L0,250 L0,0 Z".into()),
            "A draws B"
        );
        assert_eq!(
            top(&after, "B"),
            (550.0, "M0,0 L100,0 L100,350 L0,350 L0,0 Z".into()),
            "B draws C"
        );
        assert_eq!(
            top(&after, "C"),
            (350.0, "M0,0 L100,0 L100,150 L0,150 L0,0 Z".into()),
            "and C draws A: a cycle, not a chain resolved to A -> C"
        );
        // and a third of the way up the axis, where no rule fires, each glyph
        // is its own interpolation
        // 450 is a sixth of the way up a 400..700 axis
        assert!((top(&before, "A").0 - (300.0 + 100.0 / 6.0)).abs() < 1e-9);
        assert!((top(&before, "C").0 - (500.0 + 100.0 / 6.0)).abs() < 1e-9);
    }

    /// A glyph that *references* a swapped glyph follows it: `Bcomp` is a
    /// composite of `B`, and after `A <-> B` (then `B <-> C`, which no longer
    /// concerns it) it is a composite of `A`.
    ///
    /// ufo2ft remaps every component reference in the whole font as part of
    /// each swap, which is why this composes rather than cancelling out.
    #[test]
    fn instance_rules_remap_components_that_point_at_a_swapped_glyph() {
        let before = compile_instance("dspace_rules/Chain.designspace", "wght=450");
        let after = compile_instance("dspace_rules/Chain.designspace", "wght=550");

        assert_eq!(pinned(&before, "Bcomp").2, vec!["B".to_string()]);
        assert_eq!(pinned(&after, "Bcomp").2, vec!["A".to_string()]);
        // its own width is its own business
        assert_eq!(pinned(&after, "Bcomp").0, 450.0);
    }

    /// Kerning is swapped too, and — because it does not exist until after
    /// the glyphs are pinned — in the pin's second phase: literal pair keys
    /// naming either glyph, and kern group *membership*, never group names.
    ///
    /// `('A','C')` through `A <-> B` then `B <-> C` becomes `('C','B')`, and
    /// the groups `kern1.A = [A]` / `kern2.C = [C]` become `[C]` / `[B]`.
    /// Both measured from `fontmake -m Chain.designspace -i`.
    #[test]
    fn instance_rules_swap_kerning_pairs_and_group_membership() {
        let glyph = |name: &str| KernSide::Glyph(GlyphName::from(name));
        let kerning_of = |result: &TestCompile| {
            let at = result
                .fe_context
                .static_metadata
                .get()
                .default_location()
                .clone();
            result
                .fe_context
                .kerning_at
                .get(&FeWorkIdentifier::KernInstance(at))
        };

        let before = kerning_of(&compile_instance(
            "dspace_rules/Chain.designspace",
            "wght=450",
        ));
        assert_eq!(
            before.kerns.keys().collect::<Vec<_>>(),
            vec![&(glyph("A"), glyph("C"))]
        );

        let after = kerning_of(&compile_instance(
            "dspace_rules/Chain.designspace",
            "wght=550",
        ));
        assert_eq!(
            after.kerns.keys().collect::<Vec<_>>(),
            vec![&(glyph("C"), glyph("B"))]
        );
        assert_eq!(
            after.kerns.values().next().map(|v| v.into_inner()),
            Some(-60.0)
        );
        let members = |group: KernGroup| {
            after
                .groups
                .get(&group)
                .map(|m| m.iter().map(|g| g.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            members(KernGroup::Side1("A".into())),
            Some(vec!["C".into()])
        );
        assert_eq!(
            members(KernGroup::Side2("C".into())),
            Some(vec!["B".into()])
        );
    }

    /// A `.glyphs` bracket layer is the same mechanism: glyphsLib mints a
    /// `X.BRACKET.varAltNN` alternate, appends it to glyph order and writes a
    /// rule substituting the parent with it. Pinning inside the bracket swaps
    /// them — and the alternate *stays in the font*, GID and all, with no cmap
    /// entry, exactly as `fontmake -g ... -i` leaves it.
    ///
    /// The source has no "Axis Location", so the axis is user == design, 40..200,
    /// as Glyphs reads it (the instances' weight classes 100 and 900 are only
    /// OS/2 values), and the bracket's `min = 150` is user 150: `wght=200`, the
    /// Bold master, is inside it and `wght=40`, the Thin master, is not.
    /// `yen` is a composite of `peso` (`uni20B1`) and has a bracket layer of
    /// its own, so both swaps happen and the component references compose.
    ///
    /// Verified against `fontmake -g LibreFranklin-bracketlayer.glyphs -i`,
    /// whose user space for this source is glyphsLib's 100..900, at the same two
    /// masters: `glyf`, `cmap`, `hmtx`, `post` and `GDEF` byte-identical.
    #[test]
    fn instance_of_a_bracket_layer_source_keeps_the_alternate() {
        let outside = compile_instance("glyphs3/LibreFranklin-bracketlayer.glyphs", "wght=40");
        let inside = compile_instance("glyphs3/LibreFranklin-bracketlayer.glyphs", "wght=200");

        for result in [&outside, &inside] {
            assert_eq!(
                result
                    .fe_context
                    .glyph_order
                    .get()
                    .names()
                    .map(|name| name.to_string())
                    .collect::<Vec<_>>(),
                vec![
                    ".notdef",
                    "peso",
                    "yen",
                    "peso.BRACKET.varAlt01",
                    "yen.BRACKET.varAlt01"
                ],
                "the alternate is never pruned"
            );
            assert_eq!(
                cmap_names(result),
                BTreeMap::from([(0xa5, "yen".to_string()), (0x20b1, "peso".to_string())]),
                "and never gains a codepoint"
            );
        }

        // masters: peso 750/786 (Thin/Bold), the bracket layer 780/746
        assert_eq!(pinned(&outside, "peso").0, 750.0);
        assert_eq!(pinned(&outside, "peso.BRACKET.varAlt01").0, 780.0);
        assert_eq!(pinned(&inside, "peso").0, 746.0, "the bracket's width");
        assert_eq!(pinned(&inside, "peso.BRACKET.varAlt01").0, 786.0);
        // yen composes both swaps and still reads as a plain composite
        assert_eq!(pinned(&inside, "yen").2, vec!["peso".to_string()]);
        assert_eq!(
            pinned(&inside, "yen.BRACKET.varAlt01").2,
            vec!["peso.BRACKET.varAlt01".to_string()]
        );
        assert_eq!(pinned(&inside, "yen").0, 746.0);
    }

    /// `processing="last"` is a variable-font concern (it picks `rclt` over
    /// `rvrn` for the feature variations table), so a pinned instance treats
    /// it exactly like `processing="first"`.
    #[test]
    fn instance_rules_ignore_the_processing_attribute() {
        // one rule, bar -> plus from Weight 550, the only difference being
        // <rules processing="last">
        let first = compile_instance("dspace_rules/CustomFeatures.designspace", "wght=600");
        let last = compile_instance("dspace_rules/Last.designspace", "wght=600");

        assert_eq!(pinned(&first, "bar"), pinned(&last, "bar"));
        assert_eq!(pinned(&first, "plus"), pinned(&last, "plus"));
        // and it really did swap
        assert_eq!(pinned(&last, "bar").1.matches('L').count(), 12);
    }

    /// The instance has no feature variations of its own: the rules were
    /// spent on the swap, and there are no axes left to condition them on.
    #[test]
    fn instance_has_no_feature_variations() {
        let variable = TestCompile::compile_source("dspace_rules/Basic.designspace");
        assert!(
            variable
                .font()
                .gsub()
                .unwrap()
                .feature_variations()
                .is_some(),
            "the variable font has them"
        );

        let result = compile_instance("dspace_rules/Basic.designspace", "wght=550");
        assert!(result.fe_context.static_metadata.get().variations.is_none());
        assert!(result.font().gsub().unwrap().feature_variations().is_none());
    }

    // ---- --flavor otf --instance ----

    /// The CFF path refuses a variable source; a pinned one is not variable.
    #[test]
    fn cff_instance_of_a_variable_source() {
        let result = compile_cff_instance("glyphs3/WghtVar.glyphs", "wght=400");
        let font = result.font();

        assert!(font.table_data(Tag::new(b"CFF ")).is_some());
        assert!(font.table_data(Tag::new(b"glyf")).is_none());
        assert!(font.table_data(Tag::new(b"gvar")).is_none());

        // the composite is decomposed *after* interpolation, so it draws
        let outlines = font.outline_glyphs();
        let gid = result.get_gid("manual-component");
        assert!(
            outlines.get(GlyphId::from(gid)).is_some(),
            "manual-component should be a real CFF glyph"
        );
    }

    /// Pinned at Regular, the Private DICT carries Regular's alignment zones.
    ///
    /// Only Regular states zones in this source (Bold's metrics have no
    /// overshoot), and a pin that lands on a master has one contributing term,
    /// so its values come through verbatim.
    #[test]
    fn cff_instance_private_dict_has_the_pinned_master_blues() {
        use write_fonts::read::ps::cff::CffFontRef;

        let result = compile_cff_instance("glyphs3/WghtVar.glyphs", "wght=400");

        // what the IR says, which is what feeds the Private DICT
        let static_metadata = result.fe_context.static_metadata.get();
        let postscript = static_metadata.postscript_default();
        assert_eq!(
            postscript
                .blue_values
                .iter()
                .map(|v| v.into_inner())
                .collect::<Vec<_>>(),
            vec![-16.0, 0.0, 737.0, 753.0],
            "baseline and ascender zones, from Regular"
        );

        // and what the font says
        let font = result.font();
        let cff =
            write_fonts::read::tables::cff::Cff::read(font.table_data(Tag::new(b"CFF ")).unwrap())
                .unwrap();
        let cff_font = CffFontRef::new_cff(cff.offset_data().as_bytes(), 0, None).unwrap();
        let (_, hints) = cff_font.subfont_hinted(0, &[]).unwrap();
        assert_eq!(
            hints
                .blues
                .values()
                .iter()
                .map(|(a, b)| (a.to_f64(), b.to_f64()))
                .collect::<Vec<_>>(),
            vec![(-16.0, 0.0), (737.0, 753.0)]
        );
        assert_eq!(
            hints
                .other_blues
                .values()
                .iter()
                .map(|(a, b)| (a.to_f64(), b.to_f64()))
                .collect::<Vec<_>>(),
            vec![(-58.0, -42.0)],
            "the descender zone"
        );
    }

    // ---- --flavor otf on a variable source: CFF2 ----

    fn cff2_bytes<'a>(font: &FontRef<'a>) -> &'a [u8] {
        font.table_data(Tag::new(b"CFF2"))
            .expect("a variable PostScript font should have CFF2")
            .as_bytes()
    }

    /// A variable source in the PostScript flavor is an OTTO font with CFF2
    /// and none of the TrueType outline tables — and it keeps `fvar`, so it
    /// really is variable.
    ///
    /// Checked against `fontmake -o variable-cff2 --optimize-cff 1`, whose
    /// table set is `head hhea maxp OS/2 hmtx cmap name post CFF2 … STAT fvar`.
    #[test]
    fn cff_flavor_of_a_variable_source_is_cff2() {
        use write_fonts::read::ps::cff::CffFontRef;
        use write_fonts::types::Version16Dot16;

        let result = compile_cff("glyphs3/WghtVar.glyphs");
        let font = result.font();

        assert!(font.table_data(Tag::new(b"CFF ")).is_none());
        assert!(font.table_data(Tag::new(b"glyf")).is_none());
        assert!(font.table_data(Tag::new(b"loca")).is_none());
        assert!(font.table_data(Tag::new(b"gvar")).is_none());
        assert!(font.fvar().is_ok(), "should still be variable");
        assert_eq!(font.maxp().unwrap().version(), Version16Dot16::VERSION_0_5);

        // CFF2 has no charset, so unlike CFF the glyph names have to be in post
        assert_eq!(font.post().unwrap().version(), Version16Dot16::VERSION_2_0);
        assert!(
            font.post()
                .unwrap()
                .glyph_name_index()
                .map(|names| !names.is_empty())
                .unwrap_or(false),
            "post 2.0 should carry the glyph names"
        );

        let cff2 = CffFontRef::new_cff2(cff2_bytes(&font), Some(1000)).unwrap();
        assert_eq!(
            cff2.charstrings().count() as usize,
            font.maxp().unwrap().num_glyphs() as usize
        );
        assert!(cff2.var_store().is_some(), "outlines should blend");
    }

    /// The same source in the default flavor is untouched by any of this.
    #[test]
    fn ttf_flavor_of_a_variable_source_is_unchanged() {
        let result = TestCompile::compile_source("glyphs3/WghtVar.glyphs");
        let font = result.font();
        assert!(font.table_data(Tag::new(b"glyf")).is_some());
        assert!(font.table_data(Tag::new(b"gvar")).is_some());
        assert!(font.table_data(Tag::new(b"CFF2")).is_none());
        assert!(font.table_data(Tag::new(b"CFF ")).is_none());
    }

    /// A static source in the PostScript flavor still gets a CFF, not a CFF2.
    #[test]
    fn cff_flavor_of_a_static_source_is_still_cff() {
        let result = compile_cff("static.designspace");
        let font = result.font();
        assert!(font.table_data(Tag::new(b"CFF ")).is_some());
        assert!(font.table_data(Tag::new(b"CFF2")).is_none());
    }

    /// CFF2 outlines interpolate: skrifa draws the same glyph differently at
    /// each end of the axis.
    #[test]
    fn cff2_glyphs_blend() {
        use skrifa::{
            MetadataProvider,
            instance::Size,
            outline::{DrawSettings, OutlinePen},
        };

        #[derive(Default)]
        struct BoxPen(Option<(f32, f32, f32, f32)>);
        impl BoxPen {
            fn add(&mut self, x: f32, y: f32) {
                self.0 = Some(match self.0 {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
        impl OutlinePen for BoxPen {
            fn move_to(&mut self, x: f32, y: f32) {
                self.add(x, y);
            }
            fn line_to(&mut self, x: f32, y: f32) {
                self.add(x, y);
            }
            fn quad_to(&mut self, _x0: f32, _y0: f32, x: f32, y: f32) {
                self.add(x, y);
            }
            fn curve_to(&mut self, _x0: f32, _y0: f32, _x1: f32, _y1: f32, x: f32, y: f32) {
                self.add(x, y);
            }
            fn close(&mut self) {}
        }

        let result = compile_cff("glyphs3/WghtVar.glyphs");
        let font = result.font();
        let gid = GlyphId::from(result.get_gid("bar"));
        let draw_at = |wght: f32| {
            let location = font.axes().location([("wght", wght)]);
            let mut pen = BoxPen::default();
            font.outline_glyphs()
                .get(gid)
                .unwrap()
                .draw(
                    DrawSettings::unhinted(Size::unscaled(), &location),
                    &mut pen,
                )
                .unwrap();
            pen.0.unwrap()
        };
        assert_ne!(
            draw_at(400.0),
            draw_at(700.0),
            "'bar' should be a different width at each master"
        );
    }

    /// Variation store index 0 belongs to the *first varying glyph in glyph
    /// order*, not to the model over every master, and the region list is
    /// accumulated in the order the sub-models are first seen.
    ///
    /// `wght_var.designspace` has three sources — Regular, Bold, and a `{600}`
    /// layer source that only `bar` appears in. Glyph order is
    /// `.notdef, plus, bar`; ufo2ft compiles a `.notdef` into every master,
    /// including the sparse one, so `.notdef` blends across all three and
    /// takes index 0. `plus`, which only Regular and Bold draw, needs a second
    /// index. Asserted against `fontmake -o variable-cff2 --optimize-cff 1`,
    /// whose `vsindex_dict` is
    /// `{0: [{}, {wght: 0.667}, {wght: 1.0}], 1: [{}, {wght: 1.0}]}`.
    #[test]
    fn cff2_vsindexes_are_numbered_by_first_varying_glyph() {
        use write_fonts::read::ps::cff::CffFontRef;

        let result = compile_cff("wght_var.designspace");
        let font = result.font();
        assert_eq!(
            result
                .fe_context
                .glyph_order
                .get()
                .names()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
            vec![".notdef", "plus", "bar"]
        );

        let cff2 = CffFontRef::new_cff2(cff2_bytes(&font), Some(1000)).unwrap();
        let store = cff2.var_store().unwrap();
        let regions: Vec<_> = store
            .variation_region_list()
            .unwrap()
            .variation_regions()
            .iter()
            .map(|region| {
                let axes = region.unwrap();
                let axis = axes.region_axes()[0];
                (
                    axis.start_coord().to_f32(),
                    axis.peak_coord().to_f32(),
                    axis.end_coord().to_f32(),
                )
            })
            .collect();
        assert_eq!(
            regions,
            vec![(0.0, 0.666687, 1.0), (0.666687, 1.0, 1.0), (0.0, 1.0, 1.0)],
            "the three-master glyph's regions come first"
        );
        let subtables: Vec<Vec<u16>> = store
            .item_variation_data()
            .iter()
            .map(|data| {
                data.unwrap()
                    .unwrap()
                    .region_indexes()
                    .iter()
                    .map(|index| index.get())
                    .collect::<Vec<u16>>()
            })
            .collect();
        assert_eq!(subtables, vec![vec![0, 1], vec![2]]);

        // and only the glyph that needs the *second* index says so
        let vsindex_prefixed = |gid: u32| {
            let program = cff2.charstrings().get(gid as usize).unwrap();
            // `<n> vsindex` is a one-byte operand plus opcode 15
            program.get(1) == Some(&15)
        };
        assert!(!vsindex_prefixed(0), ".notdef should use index 0");
        assert!(vsindex_prefixed(1), "plus needs index 1");
        assert!(!vsindex_prefixed(2), "bar should use index 0");
    }

    /// A glyph whose masters all agree gets no variation store index, and
    /// neither does one that draws nothing.
    #[test]
    fn cff2_static_and_empty_glyphs_carry_no_vsindex() {
        use write_fonts::read::ps::cff::CffFontRef;

        let result = compile_cff("glyphs3/WghtVar.glyphs");
        let font = result.font();
        let cff2 = CffFontRef::new_cff2(cff2_bytes(&font), Some(1000)).unwrap();

        let program = |name: &str| {
            let gid = result.get_gid(name).to_u16() as usize;
            cff2.charstrings().get(gid).unwrap().to_vec()
        };
        assert!(program("space").is_empty(), "an empty glyph draws nothing");
        for name in ["space", "bar", "hyphen"] {
            assert_ne!(program(name).get(1), Some(&15), "{name} needs no vsindex");
        }
    }

    /// The Private DICT blends against variation store index 0's sub-model,
    /// and only for keys the *default* master's DICT holds.
    ///
    /// In this source only Regular states alignment zones; Bold states none,
    /// so ufo2ft's Bold Private DICT has no `BlueValues` at all and varLib
    /// discards the key rather than blending it, leaving Regular's array
    /// verbatim. `BlueScale` and `BlueFuzz` *do* blend, because cffLib fills
    /// those in for Bold with the CFF defaults (0.039625 and 1). Checked
    /// against fontmake's merged DICT:
    /// `BlueValues [-16, 0, 737, 753]`, `OtherBlues [-58, -42]`,
    /// `BlueScale [0.046875, -0.0072499999999999995]`, `BlueFuzz [0, 1]`.
    #[test]
    fn cff2_private_dict_blends_against_vsindex_zero() {
        use write_fonts::read::ps::cff::CffFontRef;

        let result = compile_cff("glyphs3/WghtVar.glyphs");
        let font = result.font();
        let cff2 = CffFontRef::new_cff2(cff2_bytes(&font), Some(1000)).unwrap();

        let zones = |wght: f32| {
            let coords = [F2Dot14::from_f32(wght)];
            let (_, hints) = cff2.subfont_hinted(0, &coords).unwrap();
            (
                hints
                    .blues
                    .values()
                    .iter()
                    .map(|(a, b)| (a.to_f64(), b.to_f64()))
                    .collect::<Vec<_>>(),
                hints.other_blues.values().len(),
            )
        };
        // the discarded key is Regular's, at both ends of the axis
        assert_eq!(
            zones(0.0),
            (vec![(-16.0, 0.0), (737.0, 753.0)], 1),
            "Regular's zones"
        );
        assert_eq!(zones(1.0), zones(0.0), "BlueValues does not blend");

        // BlueFuzz does: 0 in Regular, cffLib's default 1 for Bold
        let fuzz = |wght: f32| {
            let coords = [F2Dot14::from_f32(wght)];
            cff2.subfont_hinted(0, &coords)
                .unwrap()
                .1
                .blue_fuzz
                .to_f64()
        };
        assert_eq!(fuzz(0.0), 0.0);
        assert_eq!(fuzz(1.0), 1.0);
    }

    fn copy_dir(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let dst = dst.join(entry.file_name());
            if entry.path().is_dir() {
                copy_dir(&entry.path(), &dst);
            } else {
                fs::copy(entry.path(), &dst).unwrap();
            }
        }
    }

    /// All files under `dir`, recursively, sorted for deterministic zip order.
    fn walk_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(walk_files(&path));
            } else {
                files.push(path);
            }
        }
        files.sort();
        files
    }

    /// Zip `ufo_dir` (e.g. `.../Foo.ufo`) into `dest_dir/Foo.ufoz`.
    ///
    /// Entries are nested under a single `Foo.ufo/` root directory, as the UFO
    /// spec requires.
    fn zip_ufo(ufo_dir: &Path, dest_dir: &Path) -> std::path::PathBuf {
        let ufo_name = ufo_dir.file_name().unwrap().to_str().unwrap();
        let stem = ufo_dir.file_stem().unwrap().to_str().unwrap();
        let dest = dest_dir.join(format!("{stem}.ufoz"));
        let mut writer = zip::ZipWriter::new(fs::File::create(&dest).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for entry in walk_files(ufo_dir) {
            let rel = entry.strip_prefix(ufo_dir).unwrap();
            let zip_name = format!("{ufo_name}/{}", rel.to_string_lossy());
            writer.start_file(zip_name, opts).unwrap();
            std::io::Write::write_all(&mut writer, &fs::read(&entry).unwrap()).unwrap();
        }
        writer.finish().unwrap();
        dest
    }

    /// A copy of `wght_var.designspace` in a tempdir with `WghtVar-Regular.ufo`
    /// replaced by a `.ufoz` of the same content; `WghtVar-Bold.ufo` stays a
    /// directory.
    fn zipped_wght_var_designspace(tmp: &Path) -> std::path::PathBuf {
        copy_dir(
            &testdata_dir().join("WghtVar-Bold.ufo"),
            &tmp.join("WghtVar-Bold.ufo"),
        );
        zip_ufo(&testdata_dir().join("WghtVar-Regular.ufo"), tmp);
        let designspace = tmp.join("wght_var.designspace");
        fs::write(
            &designspace,
            fs::read_to_string(testdata_dir().join("wght_var.designspace"))
                .unwrap()
                .replace(
                    r#"filename="WghtVar-Regular.ufo""#,
                    r#"filename="WghtVar-Regular.ufoz""#,
                ),
        )
        .unwrap();
        designspace
    }

    /// Assert two compiled fonts are identical, table by table, except for the
    /// head fields that depend on when the compile ran: checkSumAdjustment,
    /// created and modified.
    fn assert_fonts_equal_ignoring_timestamps(a: &[u8], b: &[u8]) {
        fn tables(raw: &[u8]) -> BTreeMap<Tag, Vec<u8>> {
            let font = FontRef::new(raw).unwrap();
            font.table_directory
                .table_records()
                .iter()
                .map(|record| {
                    let tag = record.tag();
                    let mut data = font.table_data(tag).unwrap().as_bytes().to_vec();
                    if tag == Tag::new(b"head") {
                        data[8..12].fill(0); // checkSumAdjustment
                        data[20..36].fill(0); // created, modified
                    }
                    (tag, data)
                })
                .collect()
        }
        let (a, b) = (tables(a), tables(b));
        assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
        for (tag, data) in a.iter() {
            assert!(Some(data) == b.get(tag), "{tag} table differs");
        }
    }

    #[test]
    fn zipped_ufo_designspace_compiles_identically_to_directory() {
        let tmp = tempdir().unwrap();
        let designspace = zipped_wght_var_designspace(tmp.path());

        let zipped = TestCompile::compile_source(designspace.to_str().unwrap());
        let dir = TestCompile::compile_source("wght_var.designspace");

        assert_fonts_equal_ignoring_timestamps(&zipped.raw_font, &dir.raw_font);
    }

    #[test]
    fn bare_ufoz_compiles_identically_to_directory() {
        let tmp = tempdir().unwrap();
        let ufoz = zip_ufo(&testdata_dir().join("WghtVar-Regular.ufo"), tmp.path());

        let zipped = TestCompile::compile_source(ufoz.to_str().unwrap());
        let dir = TestCompile::compile_source("WghtVar-Regular.ufo");

        assert_fonts_equal_ignoring_timestamps(&zipped.raw_font, &dir.raw_font);
    }

    #[test]
    fn zipped_master_fea_error_names_its_features_file() {
        let tmp = tempdir().unwrap();
        let src_dir = testdata_dir().join("variable_fea");
        for name in ["VarFea-Regular.ufo", "VarFea-Bold.ufo"] {
            copy_dir(&src_dir.join(name), &tmp.path().join(name));
        }
        fs::write(
            tmp.path().join("VarFea-Bold.ufo/features.fea"),
            "feature ss01 {\n    pos A <30 0 40 0;\n} ss01;\n",
        )
        .unwrap();
        let regular = zip_ufo(&tmp.path().join("VarFea-Regular.ufo"), tmp.path());
        let bold = zip_ufo(&tmp.path().join("VarFea-Bold.ufo"), tmp.path());
        let designspace = tmp.path().join("VarFea.designspace");
        fs::write(
            &designspace,
            fs::read_to_string(src_dir.join("VarFea.designspace"))
                .unwrap()
                .replace(".ufo\"", ".ufoz\""),
        )
        .unwrap();

        let mut result = TestCompile::new(designspace.to_str().unwrap(), |options| options);
        let error = result.run_expect_err();
        let Error::Backend(fontbe::error::Error::FeaCompileError(error)) = &error else {
            panic!("expected a FEA error, got {error:?}");
        };
        let diagnostics = error.diagnostics().unwrap().display().to_string();
        let bold_fea = bold.join("features.fea").display().to_string();
        let regular_fea = regular.join("features.fea").display().to_string();
        assert!(
            diagnostics.contains(&format!(" {bold_fea} ")),
            "expected {bold_fea} in:\n{diagnostics}"
        );
        assert!(!diagnostics.contains(&regular_fea), "{diagnostics}");
    }

    #[test]
    fn bare_ufo_json_compiles_identically_to_directory() {
        let json = TestCompile::compile_source("WghtVar-Regular.ufo.json");
        let dir = TestCompile::compile_source("WghtVar-Regular.ufo");

        assert_fonts_equal_ignoring_timestamps(&json.raw_font, &dir.raw_font);
    }

    fn source_error(path: &Path) -> String {
        let Err(error) = Input::new(path)
            .unwrap()
            .create_source(&SourceOptions::default())
        else {
            panic!("loading {} should have failed", path.display());
        };
        error.display_with_causes().to_string()
    }

    const TOO_MANY_BLUE_VALUES: &str = "the Postscript field 'postscriptBlueValues' \
        must contain at most 14 items but found 16";

    #[test]
    fn ufo_load_error_includes_its_cause() {
        let tmp = tempdir().unwrap();
        let ufo = tmp.path().join("WghtVar-Regular.ufo");
        copy_dir(&testdata_dir().join("WghtVar-Regular.ufo"), &ufo);
        let fontinfo = ufo.join("fontinfo.plist");
        let values: String = (0..16)
            .map(|i| format!("<integer>{}</integer>", i * 10))
            .collect();
        fs::write(
            &fontinfo,
            fs::read_to_string(&fontinfo).unwrap().replace(
                "<dict>",
                &format!("<dict><key>postscriptBlueValues</key><array>{values}</array>"),
            ),
        )
        .unwrap();

        assert_eq!(
            source_error(&ufo),
            format!(
                "Reading source failed for '{}': failed to load font info data: \
                 fontinfo.plist contains invalid data: {TOO_MANY_BLUE_VALUES}",
                ufo.display()
            )
        );
    }

    #[test]
    fn ufo_json_load_error_includes_its_cause() {
        let tmp = tempdir().unwrap();
        let ufo = tmp.path().join("WghtVar-Regular.ufo.json");
        let values = (0..16)
            .map(|i| (i * 10).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(
            &ufo,
            fs::read_to_string(testdata_dir().join("WghtVar-Regular.ufo.json"))
                .unwrap()
                .replace(
                    r#""info": {"#,
                    &format!(r#""info": {{ "postscriptBlueValues": [{values}],"#),
                ),
        )
        .unwrap();

        assert_eq!(
            source_error(&ufo),
            format!(
                "Reading source failed for '{}': failed to load UFO from ufoLib2 JSON file: \
                 font info contains invalid data: {TOO_MANY_BLUE_VALUES}",
                ufo.display()
            )
        );
    }

    #[test]
    fn load_error_cause_already_in_message_is_not_repeated() {
        let tmp = tempdir().unwrap();
        let ufo = tmp.path().join("Truncated.ufo.json");
        fs::write(&ufo, "{").unwrap();

        assert_eq!(
            source_error(&ufo),
            format!(
                "Reading source failed for '{}': failed to load UFO from ufoLib2 JSON file: \
                 failed to parse JSON: EOF while parsing an object at line 1 column 1",
                ufo.display()
            )
        );
    }

    // ---- --instance: the frontend selects, else the IR is pinned ----

    /// What `--instance` resolves to: `None` when the frontend selected the
    /// instance itself, else the pin that interpolates it.
    fn resolved_instance(source: &str, instance: &str) -> Option<InstanceSpec> {
        let input = Input::new(&testdata_dir().join(source)).unwrap();
        let source_options = SourceOptions {
            instance: Some(instance.to_string()),
            ..Default::default()
        };
        let (_source, options) =
            create_source_or_pin(&input, &source_options, Options::default()).unwrap();
        options.instance
    }

    #[rstest]
    // the name the source lists it under
    #[case("glyphs3/WghtVar_Instances.glyphs", "WghtVar Bold")]
    // the style name only that instance has
    #[case("glyphs3/WghtVar_Instances.glyphs", "Bold")]
    #[case("wght_var.designspace", "Wght Var Bold")]
    #[case("wght_var.designspace", "Bold")]
    fn an_instance_on_a_master_is_selected_by_the_frontend(
        #[case] source: &str,
        #[case] instance: &str,
    ) {
        assert_eq!(resolved_instance(source, instance), None);
    }

    #[rstest]
    #[case("Bag Of Statics Medium")]
    #[case("Medium")]
    fn an_instance_between_masters_is_pinned(#[case] instance: &str) {
        assert_eq!(
            resolved_instance("glyphs3/BagOfStatics.glyphs", instance),
            Some(InstanceSpec::Named(instance.to_string()))
        );
    }

    #[test]
    fn a_location_is_pinned() {
        assert_eq!(
            resolved_instance("glyphs3/WghtVar_Instances.glyphs", "wght=550"),
            Some("wght=550".parse().unwrap())
        );
    }

    /// The pin finds an instance by the name the source lists it under as
    /// well as by its style name, and builds the same font either way.
    #[rstest]
    #[case("glyphs3/WghtVar_Instances.glyphs", "Bold", "WghtVar Bold")]
    #[case("wght_var.designspace", "Bold", "Wght Var Bold")]
    fn an_interpolated_instance_goes_by_either_name(
        #[case] source: &str,
        #[case] style: &str,
        #[case] listed: &str,
    ) {
        let glyf = |name: &str| {
            let result = compile_instance(source, name);
            assert!(result.font().table_data(Tag::new(b"fvar")).is_none());
            result
                .font()
                .table_data(Tag::new(b"glyf"))
                .unwrap()
                .as_bytes()
                .to_vec()
        };
        assert_eq!(glyf(style), glyf(listed));
    }

    // ---- --instance on a source with one master and no axes ----
    //
    // glyphs3/SingleMaster.glyphspackage was made by Glyphs 3.5 from Shantell
    // Sans: one master, and instances "Regular" (twice, the second one for
    // TrueType), "Regular" of the families "Shantell Single Tabular" (Rename
    // Glyphs zero..nine=*.tnum) and "Shantell Single Caps" (Remove Glyphs
    // a..z), "Display", and an inactive "Regular" of "Shantell Single Off".
    // What is asserted here is what Glyphs' own export of each has.

    const SINGLE_MASTER: &str = "glyphs3/SingleMaster.glyphspackage";

    fn single_master_error(instance: &str) -> String {
        let input = Input::new(&testdata_dir().join(SINGLE_MASTER)).unwrap();
        let source_options = SourceOptions {
            instance: Some(instance.to_string()),
            ..Default::default()
        };
        match create_source_or_pin(&input, &source_options, Options::default()) {
            Ok(_) => panic!("{instance} should not be selectable"),
            Err(e) => e.to_string(),
        }
    }

    #[rstest]
    // two instances have this full name; the first is built
    #[case("Shantell Single Regular", "Shantell Single", 83, true, 405)]
    #[case(
        "Shantell Single Tabular Regular",
        "Shantell Single Tabular",
        83,
        true,
        700
    )]
    #[case("Shantell Single Caps Regular", "Shantell Single Caps", 57, false, 405)]
    #[case("Shantell Single Display", "Shantell Single Display", 83, true, 405)]
    fn a_single_master_instance_is_built_by_its_full_name(
        #[case] instance: &str,
        #[case] family: &str,
        #[case] num_glyphs: u16,
        #[case] has_lowercase: bool,
        #[case] one_advance: u16,
    ) {
        let mut result = TestCompile::new_with_source_options(
            SINGLE_MASTER,
            &SourceOptions {
                instance: Some(instance.to_string()),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        let font = result.font();
        assert!(font.fvar().is_err(), "{instance} must be static");
        assert_eq!(
            resolve_name(&font.name().unwrap(), NameId::FAMILY_NAME).as_deref(),
            Some(family)
        );
        assert_eq!(font.maxp().unwrap().num_glyphs(), num_glyphs);
        let charmap = font.charmap();
        assert_eq!(charmap.map('a').is_some(), has_lowercase);
        // Rename Glyphs swaps drawings, so the tabular font's "one" is wide
        let one = charmap.map('1').unwrap();
        assert_eq!(font.hmtx().unwrap().advance(one), Some(one_advance));
    }

    #[test]
    fn a_style_name_one_family_has_is_selected_by_the_frontend() {
        assert_eq!(resolved_instance(SINGLE_MASTER, "Display"), None);
    }

    #[test]
    fn a_style_name_several_families_share_lists_their_full_names() {
        let error = single_master_error("Regular");
        assert_eq!(
            error,
            "--instance \"Regular\" is the style name of several instances; select one by its \
             full name: \"Shantell Single Regular\", \"Shantell Single Tabular Regular\", \
             \"Shantell Single Caps Regular\""
        );
    }

    #[rstest]
    #[case("Shantell Single Off Regular", "that instance is inactive")]
    #[case("Nope", "no instance has that name")]
    fn a_name_a_static_source_cannot_select_says_why(#[case] instance: &str, #[case] why: &str) {
        let error = single_master_error(instance);
        assert!(error.contains(why), "{error}");
        assert!(!error.contains("variable"), "{error}");
    }

    #[test]
    fn a_location_on_a_static_source_needs_a_variable_one() {
        let input = Input::new(&testdata_dir().join(SINGLE_MASTER)).unwrap();
        let source_options = SourceOptions {
            instance: Some("wght=400".to_string()),
            ..Default::default()
        };
        let (source, options) =
            create_source_or_pin(&input, &source_options, Options::default()).unwrap();
        let error = generate_font(source, options).unwrap_err().to_string();
        assert!(error.contains("requires a variable source"), "{error}");
    }

    // glyphs3/SingleMasterStrokes.glyphspackage is the same source with
    // stroked paths, made by Glyphs 3.5: "hyphen" draws one, "endash" uses
    // the non-exporting "_stroke.part" that draws one, and "underscore" uses
    // "endash". "_stroke.unused", stroked, is used by nothing and doesn't
    // export; "emdash" is an open path without a stroke.

    /// A glyph's bounding box in glyf, as (xMin, yMin, xMax, yMax).
    fn glyf_bounds(result: &TestCompile, name: &str) -> (i16, i16, i16, i16) {
        let glyphs = result.glyphs();
        let glyphs = glyphs.read();
        let glyph = glyphs[result.get_glyph_index(name).unwrap() as usize]
            .as_ref()
            .unwrap_or_else(|| panic!("{name} is blank"));
        (glyph.x_min(), glyph.y_min(), glyph.x_max(), glyph.y_max())
    }

    #[rstest]
    #[case(None)]
    #[case(Some("Shantell Single Strokes Display"))]
    // its Remove Glyphs takes out only lowercase
    #[case(Some("Shantell Single Caps Regular"))]
    fn path_strokes_are_drawn_as_glyphs_exports_them(#[case] instance: Option<&str>) {
        let mut result = TestCompile::new_with_source_options(
            "glyphs3/SingleMasterStrokes.glyphspackage",
            &SourceOptions {
                instance: instance.map(str::to_string),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        // the bounds of Glyphs 3.5's own export, which draws each with a
        // round-capped 60-unit stroke
        for (name, bounds) in [
            ("hyphen", (50, 270, 450, 330)),
            ("endash", (30, 250, 470, 310)),
            ("underscore", (30, -126, 470, -66)),
        ] {
            let got = glyf_bounds(&result, name);
            let off = [
                got.0 - bounds.0,
                got.1 - bounds.1,
                got.2 - bounds.2,
                got.3 - bounds.3,
            ];
            assert!(
                off.iter().all(|d| d.abs() <= 1),
                "{name}: {got:?}, Glyphs exports {bounds:?}"
            );
        }
    }

    // glyphs3/StrokeProbe/ isolates one stroke rule per glyph, with Glyphs
    // 3.5's own export of it (see its README).

    type Polyline = Vec<kurbo::Point>;

    fn flatten(paths: &[kurbo::BezPath]) -> Vec<Polyline> {
        paths
            .iter()
            .map(|path| {
                let mut line = Vec::new();
                kurbo::flatten(path, 0.05, |el| match el {
                    kurbo::PathEl::MoveTo(p) | kurbo::PathEl::LineTo(p) => line.push(p),
                    _ => (),
                });
                line
            })
            .collect()
    }

    /// The furthest any point of `a`'s outline lies from `b`'s.
    fn directed(a: &[Polyline], b: &[Polyline]) -> f64 {
        let nearest = |p: kurbo::Point| {
            b.iter()
                .flat_map(|c| {
                    (0..c.len()).map(move |j| {
                        kurbo::ParamCurveNearest::nearest(
                            &kurbo::Line::new(c[j], c[(j + 1) % c.len()]),
                            p,
                            1e-6,
                        )
                        .distance_sq
                        .sqrt()
                    })
                })
                .fold(f64::MAX, f64::min)
        };
        a.iter()
            .flat_map(|c| (0..c.len()).map(move |i| (c[i], c[(i + 1) % c.len()])))
            .flat_map(|(p, q)| (0..4).map(move |k| p.lerp(q, k as f64 / 4.0)))
            .map(nearest)
            .fold(0.0, f64::max)
    }

    /// Glyphs' export, as the fixture's JSON dump of its charstrings.
    fn stroke_probe_truth() -> BTreeMap<String, Vec<kurbo::BezPath>> {
        let raw = fs::read_to_string(
            testdata_dir().join("glyphs3/StrokeProbe/StrokeProbe-Glyphs35.outlines.json"),
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let pt = |v: &serde_json::Value| {
            kurbo::Point::new(v[0].as_f64().unwrap(), v[1].as_f64().unwrap())
        };
        json.as_object()
            .unwrap()
            .iter()
            .map(|(name, data)| {
                let mut paths = Vec::new();
                let mut path = kurbo::BezPath::new();
                for op in data["ops"].as_array().unwrap() {
                    let pts = op[1].as_array().unwrap();
                    match op[0].as_str().unwrap() {
                        "moveTo" => path.move_to(pt(&pts[0])),
                        "lineTo" => path.line_to(pt(&pts[0])),
                        "curveTo" => path.curve_to(pt(&pts[0]), pt(&pts[1]), pt(&pts[2])),
                        "closePath" => {
                            path.close_path();
                            paths.push(std::mem::take(&mut path));
                        }
                        other => panic!("unexpected op {other}"),
                    }
                }
                (name.clone(), paths)
            })
            .collect()
    }

    #[test]
    fn every_stroke_probe_matches_the_glyphs_export() {
        // Glyphs fits each offset with one cubic, which strays up to ~4.6
        // units from the true offset; glyphs-stroke keeps to half a unit
        const TOLERANCE: f64 = 5.0;
        // exported with overlaps kept, so each stroke is its own contour
        let result =
            TestCompile::compile_source_keeping_overlaps("glyphs3/StrokeProbe/StrokeProbe.glyphs");
        let mut failures = Vec::new();
        for (name, expected) in stroke_probe_truth() {
            // an open path without a stroke: Glyphs 3.5 exports it as a line
            // contour of no area, fontc as an open one
            if matches!(name.as_str(), ".notdef" | "space" | "openplain") {
                continue;
            }
            let glyph = result.read_ir_glyph(&name);
            let got = &glyph.default_instance().contours;
            let (got, expected) = (flatten(got), flatten(&expected));
            let error = directed(&got, &expected).max(directed(&expected, &got));
            if got.len() != expected.len() || error > TOLERANCE {
                failures.push(format!(
                    "{name}: {} contours vs Glyphs' {}, {error:.2} apart",
                    got.len(),
                    expected.len()
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_static_font_removes_the_overlaps_of_stroke_outlines() {
        // "cross" strokes two crossing lines: two outlines, which a static
        // font merges into one, as Glyphs' export does
        let kept =
            TestCompile::compile_source_keeping_overlaps("glyphs3/StrokeProbe/StrokeProbe.glyphs");
        assert_eq!(
            kept.read_ir_glyph("cross")
                .default_instance()
                .contours
                .len(),
            2
        );
        let removed = TestCompile::compile_source("glyphs3/StrokeProbe/StrokeProbe.glyphs");
        let glyphs = removed.glyphs();
        let glyphs = glyphs.read();
        let Some(glyf::Glyph::Simple(cross)) =
            &glyphs[removed.get_glyph_index("cross").unwrap() as usize]
        else {
            panic!("cross is a simple glyph");
        };
        assert_eq!(cross.number_of_contours(), 1);
    }

    // glyphs3/StrokesTwoMasters/ strokes one path per glyph in two masters
    // whose outlines, each fitted alone, have different nodes (see its
    // generate.py).
    const STROKES_TWO_MASTERS: &str = "glyphs3/StrokesTwoMasters/StrokesTwoMasters.glyphs";
    const STROKED_GLYPHS: [&str; 6] = ["scurve", "hook", "bracket", "inset", "ring", "bowl"];

    #[rstest]
    #[case::glyf(false)]
    #[case::cff2(true)]
    fn a_stroked_source_builds_a_variable_font(#[case] cff: bool) {
        let result = TestCompile::compile(STROKES_TWO_MASTERS, |mut options| {
            if cff {
                options.flags |= Flags::CFF_OUTLINES | Flags::DECOMPOSE_COMPONENTS;
            }
            options
        });
        let font = result.font();
        assert_eq!(font.fvar().unwrap().axis_count(), 1);
        let outlines: &[u8; 4] = if cff { b"CFF2" } else { b"gvar" };
        assert!(font.table_data(Tag::new(outlines)).is_some());
        for name in STROKED_GLYPHS {
            let glyph = result.read_ir_glyph(name);
            let shapes: Vec<Vec<usize>> = glyph
                .sources()
                .values()
                .map(|source| source.contours.iter().map(|c| c.elements().len()).collect())
                .collect();
            assert_eq!(shapes.len(), 2, "{name}");
            assert!(
                !shapes[0].is_empty() && shapes.iter().all(|s| s == &shapes[0]),
                "{name}: {shapes:?}"
            );
        }
    }

    #[rstest]
    #[case::glyf(false)]
    #[case::cff(true)]
    fn a_stroked_instance_between_masters_builds(#[case] cff: bool) {
        let result = compile_static(
            STROKES_TWO_MASTERS,
            Some("Strokes Two Masters Medium"),
            cff,
            false,
        );
        for name in STROKED_GLYPHS {
            assert!(contours_drawn(&result, name) > 0, "{name} is blank");
        }
    }

    /// The bounds of the outline of the glyph `ch` maps to: the curves'
    /// own extent, as fontTools' BoundsPen measures it, not the control box
    /// glyf stores.
    fn char_bounds(result: &TestCompile, ch: char) -> (i16, i16, i16, i16) {
        use kurbo::{BezPath, Shape};
        use skrifa::{MetadataProvider, instance::LocationRef, outline::OutlinePen};

        struct Path(BezPath);
        impl OutlinePen for Path {
            fn move_to(&mut self, x: f32, y: f32) {
                self.0.move_to((x as f64, y as f64));
            }
            fn line_to(&mut self, x: f32, y: f32) {
                self.0.line_to((x as f64, y as f64));
            }
            fn quad_to(&mut self, x0: f32, y0: f32, x: f32, y: f32) {
                self.0.quad_to((x0 as f64, y0 as f64), (x as f64, y as f64));
            }
            fn curve_to(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, x: f32, y: f32) {
                self.0.curve_to(
                    (x0 as f64, y0 as f64),
                    (x1 as f64, y1 as f64),
                    (x as f64, y as f64),
                );
            }
            fn close(&mut self) {
                self.0.close_path();
            }
        }

        let font = result.font();
        let gid = font
            .charmap()
            .map(ch)
            .unwrap_or_else(|| panic!("no glyph for {ch:?}"));
        let mut pen = Path(BezPath::new());
        font.outline_glyphs()
            .get(gid)
            .unwrap()
            .draw(
                DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                &mut pen,
            )
            .unwrap();
        let b = pen.0.bounding_box();
        let r = |v: f64| v.round() as i16;
        (r(b.x0), r(b.y0), r(b.x1), r(b.y1))
    }

    fn assert_bounds_near(got: (i16, i16, i16, i16), want: [i16; 4], tolerance: i16, what: &str) {
        let got = [got.0, got.1, got.2, got.3];
        assert!(
            got.iter()
                .zip(want)
                .all(|(g, w)| (g - w).abs() <= tolerance),
            "{what}: {got:?}, Glyphs exports {want:?} (tolerance {tolerance})"
        );
    }

    /// Glyphs 3.5 and 4.1 export glyphs3/FillProbe with these bounds, both
    /// alike (see its README): a filled stroke keeps its path's right side,
    /// whichever way the path runs.
    #[test]
    fn a_filled_stroke_keeps_its_right_side_as_glyphs_exports_it() {
        let result = TestCompile::compile_source("glyphs3/FillProbe/FillProbe.glyphs");
        for (ch, lo, hi) in [
            ('A', 150, 850),
            ('B', 200, 800),
            ('C', 100, 900),
            ('D', 250, 750),
            ('E', 200, 800),
            ('F', 300, 700),
        ] {
            assert_bounds_near(
                char_bounds(&result, ch),
                [lo, lo, hi, hi],
                1,
                &ch.to_string(),
            );
        }
    }

    /// Glyphs 3.5 (3532)'s static exports of StrokesTwoMasters: each glyph's
    /// bounds in Light and Bold, on the masters, and Medium, halfway.
    ///
    /// Glyphs exports a static instance by stroking the instance's own
    /// interpolated centerline, not by interpolating the masters' outlines;
    /// Medium's ring is 75 units thick both ways because Light gives no
    /// strokeHeight, so Glyphs interpolates none and the height is the width.
    /// Two glyphs are held more loosely: Glyphs fits the round caps of the
    /// S, a stroke five times taller than wide, with single cubics that stray
    /// up to 6 units; and the i's round inset cap swallows its 30-unit first
    /// segment, where Glyphs draws a self-overlapping cap the crate doesn't
    /// reproduce, so it is held only in Light, where the cap fits.
    #[rstest]
    #[case::light("Light", [
        ('S', [71, 51, 529, 749]), ('[', [221, -5, 700, 705]), ('h', [241, 350, 610, 694]),
        ('i', [99, 90, 601, 510]), ('o', [35, 35, 665, 665]), ('u', [100, 50, 800, 620]),
    ])]
    #[case::medium("Medium", [
        ('S', [14, -6, 586, 806]), ('[', [188, -38, 700, 739]), ('h', [209, 319, 641, 726]),
        ('i', [91, 59, 604, 540]), ('o', [13, 13, 688, 688]), ('u', [105, 50, 840, 650]),
    ])]
    #[case::bold("Bold", [
        ('S', [-43, -64, 643, 864]), ('[', [154, -72, 700, 772]), ('h', [179, 288, 672, 757]),
        ('i', [65, 28, 607, 569]), ('o', [-10, -30, 710, 730]), ('u', [110, 50, 880, 680]),
    ])]
    fn a_stroked_static_is_drawn_as_glyphs_exports_it(
        #[case] style: &str,
        #[case] glyphs: [(char, [i16; 4]); 6],
        #[values(false, true)] cff: bool,
    ) {
        let instance = format!("Strokes Two Masters {style}");
        let result = compile_static(STROKES_TWO_MASTERS, Some(&instance), cff, false);
        for (ch, want) in glyphs {
            let tolerance = match ch {
                'S' => 6,
                'i' if style != "Light" => continue,
                _ => 1,
            };
            assert_bounds_near(
                char_bounds(&result, ch),
                want,
                tolerance,
                &format!("{style} {ch:?}"),
            );
        }
    }

    /// A static instance between masters strokes its interpolated centerline:
    /// Medium's S is exactly the S stroked halfway between Light (20 by 60)
    /// and Bold (60 by 300), not the halfway interpolation of the masters'
    /// outlines, which the variable font uses.
    #[test]
    fn a_static_between_masters_strokes_its_interpolated_centerline() {
        use fontir::ir::{StrokeNode, StrokeNodeKind, StrokeSource};
        let medium = compile_static(
            STROKES_TWO_MASTERS,
            Some("Strokes Two Masters Medium"),
            false,
            true,
        );
        let node = |x: f64, y: f64, kind| StrokeNode { x, y, kind };
        let (l, o, c) = (
            StrokeNodeKind::Line,
            StrokeNodeKind::OffCurve,
            StrokeNodeKind::Curve,
        );
        let halfway = StrokeSource {
            nodes: vec![
                node(100.0, 100.0, l),
                node(400.0, 0.0, o),
                node(500.0, 300.0, o),
                node(300.0, 400.0, c),
                node(100.0, 500.0, o),
                node(200.0, 800.0, o),
                node(500.0, 700.0, c),
            ],
            closed: false,
            width: 40.0,
            height: Some(180.0),
            position: 0.0,
            cap_start: 1,
            cap_end: 1,
            fill: false,
        };
        let pinned = medium.read_ir_glyph("scurve");
        assert_eq!(pinned.default_instance().contours, halfway.outline());

        // the variable font's masters interpolate to something else
        let variable = TestCompile::compile_source_keeping_overlaps(STROKES_TWO_MASTERS);
        let glyph = variable.read_ir_glyph("scurve");
        let sources: Vec<_> = glyph.sources().values().collect();
        assert_ne!(
            sources[0].contours[0].elements().len(),
            halfway.outline()[0].elements().len(),
            "the masters' compatible outlines have the nodes of the halfway stroke"
        );
    }

    // ---- designspace discrete axes: one variable font at a time ----

    const DISCRETE: &str = "discrete_axis/DiscreteAxis.designspace";
    const DISCRETE_NO_VF: &str = "discrete_axis/DiscreteAxisNoVF.designspace";

    fn variable_font_names(source: &str) -> Vec<String> {
        Input::new(&testdata_dir().join(source))
            .unwrap()
            .variable_fonts()
            .unwrap()
            .into_iter()
            .map(|font| font.name)
            .collect()
    }

    #[test]
    fn a_designspace_lists_its_variable_fonts() {
        assert_eq!(
            variable_font_names(DISCRETE),
            ["DiscreteAxisVF", "DiscreteAxisVF-Italic"]
        );
        // without <variable-fonts>, one per discrete value, as fontTools names them
        assert_eq!(
            variable_font_names(DISCRETE_NO_VF),
            ["DiscreteAxisNoVF-VF-ital0.0", "DiscreteAxisNoVF-VF-ital1.0"]
        );
        // and with no discrete axis, the one font of the whole designspace
        assert_eq!(variable_font_names("wght_var.designspace"), ["wght_var-VF"]);
    }

    #[test]
    fn variable_fonts_are_only_a_designspace_thing() {
        let input = Input::new(&testdata_dir().join("glyphs3/WghtVar.glyphs")).unwrap();
        assert!(matches!(
            input.variable_fonts(),
            Err(Error::VariableFontUnsupported)
        ));
        assert!(matches!(
            input.create_source(&SourceOptions {
                variable_font: Some("WghtVar-VF".to_string()),
                ..Default::default()
            }),
            Err(Error::VariableFontUnsupported)
        ));
    }

    fn create_error(source: &str, source_options: &SourceOptions) -> String {
        Input::new(&testdata_dir().join(source))
            .unwrap()
            .create_source(source_options)
            .err()
            .expect("the source should be refused")
            .to_string()
    }

    #[test]
    fn several_variable_fonts_need_a_choice() {
        // never a silently dropped font: no choice is an error naming them all
        assert_eq!(
            create_error(DISCRETE, &SourceOptions::default()),
            "The source defines 2 variable fonts; choose one with \
             --variable-font: \"DiscreteAxisVF\", \"DiscreteAxisVF-Italic\""
        );
        assert_eq!(
            create_error(
                DISCRETE,
                &SourceOptions {
                    variable_font: Some("DiscreteAxisVF-Bold".to_string()),
                    ..Default::default()
                }
            ),
            "The source defines no variable font \"DiscreteAxisVF-Bold\"; \
             it defines \"DiscreteAxisVF\", \"DiscreteAxisVF-Italic\""
        );
    }

    fn compile_variable_font(source: &str, name: &str) -> TestCompile {
        let mut result = TestCompile::new_with_source_options(
            source,
            &SourceOptions {
                variable_font: Some(name.to_string()),
                ..Default::default()
            },
            |options| options,
        );
        result.run();
        result
    }

    /// A STAT axis value as (tag, value, name, flags, linked value).
    type StatValue = (Tag, f64, String, u16, Option<f64>);

    /// The STAT axes' tags and their axis values.
    fn stat_summary(result: &TestCompile) -> (Vec<Tag>, Vec<StatValue>) {
        let font = result.font();
        let stat = font.stat().unwrap();
        let names = font.name().unwrap();
        let tags: Vec<Tag> = stat
            .design_axes()
            .unwrap()
            .iter()
            .map(|axis| axis.axis_tag())
            .collect();
        let values = stat
            .offset_to_axis_values()
            .unwrap()
            .unwrap()
            .axis_values()
            .iter()
            .map(|value| match value.unwrap() {
                write_fonts::read::tables::stat::AxisValue::Format1(v) => (
                    tags[v.axis_index() as usize],
                    v.value().to_f64(),
                    resolve_name(&names, v.value_name_id()).unwrap(),
                    v.flags().bits(),
                    None,
                ),
                write_fonts::read::tables::stat::AxisValue::Format3(v) => (
                    tags[v.axis_index() as usize],
                    v.value().to_f64(),
                    resolve_name(&names, v.value_name_id()).unwrap(),
                    v.flags().bits(),
                    Some(v.linked_value().to_f64()),
                ),
                _ => panic!("unexpected axis value format"),
            })
            .collect();
        (tags, values)
    }

    /// What fontmake builds from the same designspace, per dump.py.
    #[rstest]
    #[case(DISCRETE, "DiscreteAxisVF", false)]
    #[case(DISCRETE, "DiscreteAxisVF-Italic", true)]
    #[case(DISCRETE_NO_VF, "DiscreteAxisNoVF-VF-ital0.0", false)]
    #[case(DISCRETE_NO_VF, "DiscreteAxisNoVF-VF-ital1.0", true)]
    fn a_discrete_axis_leaves_fvar_and_stays_in_stat(
        #[case] source: &str,
        #[case] name: &str,
        #[case] italic: bool,
    ) {
        let result = compile_variable_font(source, name);
        let font = result.font();
        let wght = Tag::new(b"wght");
        let ital = Tag::new(b"ital");

        let fvar = font.fvar().unwrap();
        let axes: Vec<_> = fvar
            .axes()
            .unwrap()
            .iter()
            .map(|a| (a.axis_tag(), a.min_value().to_f64(), a.max_value().to_f64()))
            .collect();
        assert_eq!(axes, [(wght, 400.0, 700.0)]);
        let names = font.name().unwrap();
        let fvar_instances: Vec<_> = fvar
            .instances()
            .unwrap()
            .iter()
            .map(|i| resolve_name(&names, i.unwrap().subfamily_name_id).unwrap())
            .collect();
        let expected_instances = if italic {
            ["Italic", "Medium Italic", "Bold Italic"]
        } else {
            ["Regular", "Medium", "Bold"]
        };
        assert_eq!(fvar_instances, expected_instances);

        let (stat_axes, stat_values) = stat_summary(&result);
        assert_eq!(stat_axes, [wght, ital]);
        let ital_label = if italic {
            (ital, 1.0, "Italic".to_string(), 0, None)
        } else {
            (ital, 0.0, "Upright".to_string(), 2, Some(1.0))
        };
        assert_eq!(
            stat_values,
            [
                (wght, 400.0, "Regular".to_string(), 2, Some(700.0)),
                (wght, 500.0, "Medium".to_string(), 0, None),
                (wght, 700.0, "Bold".to_string(), 0, None),
                ital_label,
            ]
        );

        assert_eq!(
            resolve_name(&names, NameId::SUBFAMILY_NAME).as_deref(),
            Some(if italic { "Italic" } else { "Regular" })
        );
        let os2 = font.os2().unwrap();
        assert_eq!(
            os2.fs_selection().contains(SelectionFlags::ITALIC),
            italic,
            "{:?}",
            os2.fs_selection()
        );
        assert_eq!(
            font.head().unwrap().mac_style().bits(),
            if italic { 2 } else { 0 }
        );
        assert_eq!(
            font.post().unwrap().italic_angle().to_f64(),
            if italic { -12.0 } else { 0.0 }
        );
        // the italic masters' outlines, slanted, not the upright ones
        let glyph = result.read_ir_glyph("I");
        let right = kurbo::Shape::bounding_box(&glyph.default_instance().contours[0]).x1;
        assert_eq!(right, if italic { 329.0 } else { 180.0 });
        assert_eq!(glyph.sources().len(), 2, "one master per weight");
    }

    #[test]
    fn the_variable_font_named_after_the_whole_designspace_changes_nothing() {
        let whole = TestCompile::compile_source("wght_var.designspace");
        let named = compile_variable_font("wght_var.designspace", "wght_var-VF");
        assert_eq!(whole.raw_font, named.raw_font);
    }

    /// Every instance builds through --instance, uprights and italics, on a
    /// master or between masters, from the masters at its discrete location.
    #[rstest]
    #[case("Discrete Axis Regular", "Regular", false, 400)]
    #[case("Bold", "Bold", false, 700)]
    #[case("Discrete Axis Italic", "Italic", true, 400)]
    #[case("Bold Italic", "Bold Italic", true, 700)]
    #[case("Medium", "Regular", false, 500)]
    #[case("Medium Italic", "Italic", true, 500)]
    #[case("Discrete Axis Medium Italic", "Italic", true, 500)]
    fn every_instance_of_a_discrete_designspace_builds(
        #[case] instance: &str,
        #[case] subfamily: &str,
        #[case] italic: bool,
        #[case] weight: u16,
    ) {
        let input = Input::new(&testdata_dir().join(DISCRETE)).unwrap();
        let source_options = SourceOptions {
            instance: Some(instance.to_string()),
            ..Default::default()
        };
        let (source, options) =
            create_source_or_pin(&input, &source_options, Options::default()).unwrap();
        let mut result = TestCompile::with_source(source, |mut test_options| {
            test_options.instance = options.instance;
            test_options
        });
        result.run();
        let font = result.font();
        assert!(font.fvar().is_err(), "a static has no fvar");
        let names = font.name().unwrap();
        assert_eq!(
            resolve_name(&names, NameId::SUBFAMILY_NAME).as_deref(),
            Some(subfamily)
        );
        let os2 = font.os2().unwrap();
        assert_eq!(os2.us_weight_class(), weight);
        assert_eq!(os2.fs_selection().contains(SelectionFlags::ITALIC), italic);
        assert_eq!(
            font.post().unwrap().italic_angle().to_f64(),
            if italic { -12.0 } else { 0.0 }
        );
        // I is 200 units wider than its stem: 80 at 400, 160 at 700
        let advance = font
            .hmtx()
            .unwrap()
            .advance(result.get_gid("I").into())
            .unwrap();
        let stem = 80.0 + (weight - 400) as f64 * 80.0 / 300.0;
        assert_eq!(advance, (200.0 + stem).round() as u16);
    }

    /// An instance that states only its family and style takes the
    /// style-map names its axis labels make, as fontmake's splitInterpolable
    /// gives them (fontTools' getStatNames): the elided fallback "Regular"
    /// names the family of the RIBBI four, so the Bold is "Discrete Axis
    /// Regular" Bold with typographic names 16 and 17.
    #[rstest]
    #[case("Regular", "Discrete Axis Regular", "Regular", SelectionFlags::REGULAR)]
    #[case("Medium", "Discrete Axis Medium", "Regular", SelectionFlags::REGULAR)]
    #[case("Bold", "Discrete Axis Regular", "Bold", SelectionFlags::BOLD)]
    #[case("Italic", "Discrete Axis Regular", "Italic", SelectionFlags::ITALIC)]
    #[case(
        "Medium Italic",
        "Discrete Axis Medium",
        "Italic",
        SelectionFlags::ITALIC
    )]
    #[case(
        "Bold Italic",
        "Discrete Axis Regular",
        "Bold Italic",
        SelectionFlags::BOLD.union(SelectionFlags::ITALIC)
    )]
    fn a_discrete_instance_takes_its_style_map_names_from_the_labels(
        #[case] instance: &str,
        #[case] family: &str,
        #[case] subfamily: &str,
        #[case] ribbi: SelectionFlags,
    ) {
        let input =
            Input::new(&testdata_dir().join("discrete_axis/DiscreteAxisStatNames.designspace"))
                .unwrap();
        let source_options = SourceOptions {
            instance: Some(instance.to_string()),
            ..Default::default()
        };
        let (source, options) =
            create_source_or_pin(&input, &source_options, Options::default()).unwrap();
        let mut result = TestCompile::with_source(source, |mut test_options| {
            test_options.instance = options.instance;
            test_options
        });
        result.run();
        let font = result.font();
        let names = font.name().unwrap();
        let name = |id| resolve_name(&names, id);
        assert_eq!(
            (
                name(NameId::FAMILY_NAME),
                name(NameId::SUBFAMILY_NAME),
                name(NameId::TYPOGRAPHIC_FAMILY_NAME),
                name(NameId::TYPOGRAPHIC_SUBFAMILY_NAME),
            ),
            (
                Some(family.to_string()),
                Some(subfamily.to_string()),
                Some("Discrete Axis".to_string()),
                Some(instance.to_string()),
            )
        );
        let ribbi_bits = SelectionFlags::REGULAR | SelectionFlags::BOLD | SelectionFlags::ITALIC;
        assert_eq!(font.os2().unwrap().fs_selection() & ribbi_bits, ribbi);
    }

    #[test]
    fn an_instance_between_discrete_masters_is_pinned() {
        // the frontend can't select it (it sits on no master), so it is
        // interpolated, from the part of the designspace at ital=1: see
        // every_instance_of_a_discrete_designspace_builds for the font
        let input = Input::new(&testdata_dir().join(DISCRETE)).unwrap();
        let (_source, options) = create_source_or_pin(
            &input,
            &SourceOptions {
                instance: Some("Medium Italic".to_string()),
                ..Default::default()
            },
            Options::default(),
        )
        .unwrap();
        assert_eq!(
            options.instance,
            Some(InstanceSpec::Named("Medium Italic".to_string()))
        );
    }
}
