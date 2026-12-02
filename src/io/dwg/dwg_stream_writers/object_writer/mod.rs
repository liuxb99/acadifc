//! DWG Object / Entity Writer (Sprint 4)
//!
//! Writes all DWG object records — table controls, table entries,
//! block headers, entities in each block, and non-graphical objects
//! (dictionaries, layouts, etc.).
//!
//! Ported from ACadSharp `DwgObjectWriter` (partial class across
//! `DwgObjectWriter.cs`, `…Common.cs`, `…Entities.cs`, `…Objects.cs`).
//!
//! ## Record format
//!
//! Each object record in the output stream is:
//! ```text
//! [ModularShort(len)] [merged-stream bytes] [CRC16]
//! ```
//! The merged-stream bytes contain main + text + handle sub-streams
//! interleaved per the DWG spec.

pub mod associative;
pub mod common;
pub mod class_object;
pub mod data_objects;
pub mod dynamic_block;
pub mod entities;
pub mod field;
pub mod objects;

use std::collections::HashSet;
use std::collections::VecDeque;

use crate::document::CadDocument;
use crate::entities::{EntityCommon, EntityType};
use crate::io::dwg::dwg_reference_type::DwgReferenceType;
use crate::io::dwg::dwg_stream_writers::DwgMergedWriter;
use crate::io::dwg::dwg_version::DwgVersion;
use crate::tables::{BlockRecord, TableEntry};
use crate::types::{BoundingBox3D, DxfVersion, Handle, Vector2};

// ── Helpers ─────────────────────────────────────────────────────────

/// Convert a deduplicated block name back to the DWG binary name.
///
/// In DWG format, all paper-space blocks are stored as `*Paper_Space`
/// and anonymous blocks share names like `*U`, `*D`, etc. (no numeric
/// suffixes).  Our reader adds suffixes (`*Paper_Space0`, `*U1`, …)
/// for deduplication.  This function strips them back for writing.

/// BLOCK_HEADER entries store the BARE layout name: a real AC1018 file's
/// block headers are named `*Model_Space`, `*Paper_Space`, `*Paper_Space`
/// (the layout suffix lives only on the BLOCK/ENDBLK markers, which are
/// written verbatim). Strip the numeric suffix for the header record only.
fn dwg_block_name(name: &str) -> &str {
    for prefix in &["*Model_Space", "*Paper_Space"] {
        if name
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            let rest = &name[prefix.len()..];
            if rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit()) {
                return &name[..prefix.len()];
            }
        }
    }
    // Other anonymous blocks (*D/*U/*H/*T) keep their identity suffix.
    name
}

/// BLOCK/ENDBLK marker names are written verbatim: the layout suffix is part
/// of the marker identity in a real drawing (`*Paper_Space`, `*Paper_Space0`),
/// unlike the block-header record which stores the bare name. Keeping this as
/// its own function makes the distinction explicit and testable.
fn block_marker_name(name: &str) -> &str {
    name
}

// ── Public struct ───────────────────────────────────────────────────

/// Writes all DWG object records (entities + table entries + objects)
/// into a contiguous byte stream, tracking handle→offset pairs for
/// the handle section.
pub struct DwgObjectWriter<'a> {
    /// Target DWG version (controls which fields are emitted)
    pub(super) version: DwgVersion,
    /// DXF version (for R2013/R2018 flag checks)
    pub(super) dxf_version: DxfVersion,
    /// Reference to the CAD document being written
    pub(super) document: &'a CadDocument,
    /// Per-object scratch writer (main + text + handle streams)
    pub(super) writer: DwgMergedWriter,
    /// Accumulated output bytes (all object records)
    pub(super) output: Vec<u8>,
    /// Handle → byte-offset map (for handle section)
    pub(super) handle_map: Vec<(u64, u32)>,
    /// Queue of non-graphical objects still to be written
    pub(super) object_queue: VecDeque<Handle>,
    /// Previous entity handle for pre-R2004 entity chain
    pub(super) prev_handle: Option<Handle>,
    /// Next entity handle for pre-R2004 entity chain
    pub(super) next_handle: Option<Handle>,
    /// Next handle value for allocating sub-entity handles (vertices, seqend)
    pub(super) next_alloc_handle: u64,
    /// Computed model space extents for VPort view adjustment and header EXTMIN/EXTMAX
    pub(crate) model_space_extents: Option<BoundingBox3D>,
    /// Phase 17: one encoding context for the whole write (source/target
    /// encoding, DWG code page id, file version).
    pub(super) encoding_ctx: std::sync::Arc<crate::io::dxf::code_page::EncodingContext>,
    /// SAB data entries collected during entity writing (AC1027+).
    /// Each entry is (entity_handle, sab_binary_data).
    pub(super) sab_entries: Vec<(Handle, Vec<u8>)>,
    /// Set by a modeler-entity writer immediately before it emits the common
    /// entity data, so the R2013+ `has_ds_data` bit is written `true` for a
    /// 3DSOLID/REGION/BODY/SURFACE that contributes a SAB blob to the AcDs
    /// section. `write_common_entity_data` consumes and clears it, so every
    /// other entity writes `false`.
    pub(super) pending_has_ds_data: bool,
    /// Tracks which object handles have already been written to prevent duplicates.
    pub(super) visited_objects: HashSet<Handle>,
    /// Every handle actually emitted to the object map. Central guard against
    /// writing the same handle twice (e.g. an xdictionary XRECORD reachable
    /// from more than one path): a duplicate handle is a hard DWG integrity
    /// error that AutoCAD's audit rejects, so register_* skips repeats.
    pub(super) registered_handles: HashSet<u64>,
    /// Owner handle overrides for extension dictionaries whose parent entity
    /// was re-allocated (e.g. ATTRIB children of INSERT).
    pub(super) owner_overrides: std::collections::HashMap<Handle, Handle>,
    /// Pre-allocated handles for table entries that have Handle::NULL in the
    /// document (e.g. user-created linetypes). Keyed by linetype name (uppercase).
    /// Populated before writing any table controls so controls and records agree.
    #[allow(dead_code)]
    pub(super) linetype_handles: std::collections::HashMap<String, Handle>,
    /// Fidelity errors encountered while serializing (e.g. an explicitly
    /// changed STYLE name that cannot be resolved to a table entry). A no-op
    /// save must not silently turn such a reference into NULL.
    pub(super) fidelity_errors: Vec<String>,
    /// Immutable writer plan (per-handle replay/rewrite decision) for the whole
    /// save. Shared by every parallel worker so none of them can replay bytes
    /// the planner decided to rewrite.
    pub(super) plan: std::sync::Arc<crate::io::dwg::raw_passthrough::WriterPlan>,
    /// Objects deliberately omitted from the stream, with the reason.
    pub(super) omitted_objects: Vec<String>,
    /// Records emitted by replaying preserved source bytes.
    pub(super) replayed_records: usize,
    /// Records re-serialised from the semantic model.
    pub(super) rewritten_records: usize,
    /// Layer handle captured from EntityCommon by entity_preamble.
    pub(super) pending_layer_handle: Option<Handle>,
}

struct ParallelEntityBatch {
    output: Vec<u8>,
    handle_map: Vec<(u64, u32)>,
    object_queue: VecDeque<Handle>,
    registered_handles: HashSet<u64>,
    fidelity_errors: Vec<String>,
}


/// Sanitize a pre-R2007 STYLE font file name.
///
/// AutoCAD 2006 loads SHX files through `SHLOAD`; a name containing mojibake,
/// U+FFFD or other bytes that are not representable in the drawing code page
/// makes the loader abort with `SHLOAD SHSEEK 2` while regenerating the model.
/// Repair UTF-8-in-legacy-field damage first, keep names the code page can
/// carry, and fall back to the standard `txt.shx` otherwise.

// ── Phase 16 diagnostic: single-variable string-codec matrix ──────────────
//
// CIVILCAD_P16_FIX=names|styles|text|dims|all forces the selected record
// categories through the semantic writer instead of replaying their original
// bytes, so the effect of each string fix can be isolated on one drawing.
// Temporary diagnostic switch only; releases never set it.
fn p16_fix_categories() -> Option<Vec<String>> {
    let raw = std::env::var_os("CIVILCAD_P16_FIX")?;
    Some(raw.to_string_lossy().split(',').map(|s| s.trim().to_ascii_lowercase()).collect())
}

fn p16_category_of(type_code: i16) -> &'static str {
    match type_code {
        51 | 49 | 82 | 52 | 61 | 63 | 65 | 67 | 57 | 42 | 121 | 73 | 106 => "names",
        53 => "styles",
        1 | 2 | 3 | 44 => "text",
        20..=26 | 69 => "dims",
        _ => "none",
    }
}

/// Phase 17: SHX and Big Font are different contracts. Never substitute a
/// normal SHX for a Big Font, and never rewrite a legal name — only reject
/// names that cannot be represented in the target code page, with the object
/// handle and reason reported to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FontKind { Shx, BigFont }

pub(crate) fn validate_font_name(
    name: &str,
    encoding: &'static encoding_rs::Encoding,
    kind: FontKind,
) -> Result<String, String> {
    if name.is_empty() {
        return Ok(String::new());
    }
    if name.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(format!("font name {name:?} contains a NUL or control character"));
    }
    if kind == FontKind::BigFont {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".ttf") || lower.ends_with(".ttc") || lower.ends_with(".otf") {
            return Err(format!(
                "BigFont {name:?} is a TrueType/OpenType file; BigFont must be an SHX shape font"
            ));
        }
    }
    if name.contains("\\U+") {
        return Err(format!(
            "font name {name:?} contains a literal AutoCAD escape (never a real file name)"
        ));
    }
    let mut bad = Vec::new();
    for ch in name.chars() {
        let mut buf = [0u8; 8];
        let one = ch.encode_utf8(&mut buf);
        let (_, _, unencodable) = encoding.encode(one);
        if unencodable || ch == '\u{FFFD}' {
            bad.push(ch);
        }
    }
    if bad.is_empty() {
        Ok(name.to_string())
    } else {
        let kind = match kind { FontKind::Shx => "SHX", FontKind::BigFont => "BigFont" };
        Err(format!(
            "{kind} name {name:?} is not encodable in the target code page ({} character(s)); refusing to substitute",
            bad.len()
        ))
    }
}

// Kept for the Phase 16 unit tests; superseded by validate_font_name.
fn sanitize_legacy_font_name(
    name: &str,
    encoding: &'static encoding_rs::Encoding,
) -> String {
    if name.is_empty() {
        return String::new();
    }
    let repaired =
        crate::io::dwg::legacy_text::repair_utf8_mojibake(encoding, name)
            .unwrap_or_else(|| name.to_string());
    // A literal AutoCAD `\U+XXXX` escape, a replacement character or a
    // control character is never a real font file name and is handed to
    // SHLOAD verbatim. (A Windows absolute path with backslashes is valid and
    // must be preserved.)
    if repaired.contains("\\U+")
        || repaired.contains('\u{FFFD}')
        || repaired.chars().any(|c| c.is_control())
    {
        return "txt.shx".to_string();
    }
    if repaired.is_ascii() {
        return repaired;
    }
    // Only genuine CJK font file names may stay non-ASCII; Latin-1 mojibake
    // from a damaged UTF-8 write must never reach SHLOAD.
    if !crate::io::dwg::legacy_text::has_cjk(&repaired) {
        return "txt.shx".to_string();
    }
    let encodable = repaired.chars().all(|ch| {
        let mut buf = [0u8; 8];
        let one = ch.encode_utf8(&mut buf);
        let (_, _, unencodable) = encoding.encode(one);
        !unencodable
    });
    if encodable {
        repaired
    } else {
        // Deterministic, always-installed substitute: never let a font name
        // that cannot round-trip reach SHLOAD.
        "txt.shx".to_string()
    }
}

impl<'a> DwgObjectWriter<'a> {
    /// Write a pre-R2007 NAME field (symbol-table entry, block record, layout,
    /// dictionary key, attribute tag, xref path) without ever falling back to a
    /// literal `\U+XXXX` escape, `?`, or a WHATWG-only (HKSCS) byte pair.
    ///
    /// Names are identity: AutoCAD stores them as raw drawing-code-page bytes
    /// and RENAME / COM `vla-item` / layout lookup compare those bytes.  A name
    /// that cannot be represented in the target code page is a hard fidelity
    /// error (reported with field, handle, offending character and code page)
    /// instead of silent corruption; `reject_fidelity_errors` then aborts the
    /// write.  Entity text (TEXT/MTEXT/ATTRIB content) keeps using
    /// `write_variable_text_entity`, where `\U+XXXX` is AutoCAD semantics.
    pub(super) fn write_name(&mut self, field: &str, handle: Handle, text: &str) {
        if self.dxf_version >= crate::types::DxfVersion::AC1021 {
            // R2007+ stores names as UTF-16: lossless for every character.
            self.writer.write_variable_text(text);
            return;
        }
        match crate::io::dwg::legacy_text::encode_legacy_name(
            self.encoding_ctx.target_encoding,
            text,
        ) {
            Ok(_) => self.writer.write_variable_text(text),
            Err(error) => {
                self.fidelity_errors.push(format!(
                    "{field} handle {:#X}: {error}",
                    handle.value()
                ));
                // These bytes are never published: reject_fidelity_errors aborts
                // the write before the file is finalized.
                self.writer.write_variable_text("");
            }
        }
    }

    /// Return the original record bytes for an untouched, same-version object.
    /// Only AC1018 text updates opt into this MVP; changed handles and any
    /// cross-version write fall back to the normal semantic serializer.
    pub(super) fn preserved_raw_record(
        &self,
        handle: Handle,
    ) -> Option<&crate::document::RawObjectRecord> {
        if self.dxf_version != crate::types::DxfVersion::AC1018 {
            return None;
        }
        if !self.plan.is_replay(handle) {
            return None;
        }
        if let Some(set) = p16_fix_categories() {
            let type_code = self
                .document
                .raw_object_records
                .get(&handle)
                .map(|record| record.type_code)
                .unwrap_or(0);
            let category = p16_category_of(type_code);
            if category != "none"
                && (set.iter().any(|c| c == "all") || set.iter().any(|c| c == category))
            {
                return None;
            }
        }
        // Phase 17: when source and target code pages differ, a verbatim
        // replay would carry source bytes into the target file. Re-encode
        // every string-bearing category instead.
        if self.encoding_ctx.transcoding {
            let type_code = self
                .document
                .raw_object_records
                .get(&handle)
                .map(|record| record.type_code)
                .unwrap_or(0);
            if matches!(
                p16_category_of(type_code),
                "names" | "styles" | "text" | "dims"
            ) {
                return None;
            }
        }
        // A replayed STYLE record keeps its original bytes, so a corrupted
        // font name would survive a no-op save and still crash AutoCAD. Force
        // such styles through the semantic writer so the name is sanitized.
        if let Some(style) = self
            .document
            .text_styles
            .iter()
            .find(|style| style.handle.value() == handle.value())
        {
            let encoding = crate::io::dxf::code_page::encoding_from_code_page(
                &self.document.header.code_page,
            )
            .unwrap_or(encoding_rs::WINDOWS_1252);
            if sanitize_legacy_font_name(&style.font_file, encoding) != style.font_file
                || sanitize_legacy_font_name(&style.big_font_file, encoding) != style.big_font_file
            {
                return None;
            }
        }
        self.document
            .raw_object_records
            .get(&handle)
            .filter(|record| record.version == self.dxf_version)
    }
    // ── Constructor ─────────────────────────────────────────────────

    /// Create a new object writer for the given document and version.
    pub fn new(document: &'a CadDocument) -> crate::error::Result<Self> {
        let ctx = std::sync::Arc::new(
            crate::io::dxf::code_page::EncodingContext::new(document),
        );
        Self::new_with_context(document, ctx)
    }

    /// Construct with an encoding context computed once by the caller.
    pub fn new_with_context(
        document: &'a CadDocument,
        encoding_ctx: std::sync::Arc<crate::io::dxf::code_page::EncodingContext>,
    ) -> crate::error::Result<Self> {
        let version = DwgVersion::from_dxf_version(document.version)?;
        let dxf_version = document.version;
        let encoding = encoding_ctx.target_encoding;
        let writer = DwgMergedWriter::with_encoding(version, dxf_version, encoding);

        // Compute safe starting handle for allocation.
        // document.header.handle_seed may be stale (e.g. DWG roundtrip
        // without resolve_references), so scan all handles and use whichever
        // value is higher.
        let mut max_h = document.header.handle_seed;
        for entity in document.entities() {
            let h = entity.common().handle.value() + 1;
            if h > max_h { max_h = h; }
            // Preserved child handles must also be excluded from allocation:
            // re-issuing a VERTEX/SEQEND handle corrupts the parent's owned
            // handle list and the block entity chain.
            match entity {
                EntityType::Polyline2D(e) => {
                    for v in &e.vertices {
                        if v.handle.value() + 1 > max_h { max_h = v.handle.value() + 1; }
                    }
                    if let Some(sh) = e.seqend_handle {
                        if sh.value() + 1 > max_h { max_h = sh.value() + 1; }
                    }
                }
                _ => {}
            }
        }
        for (handle, _) in &document.objects {
            let h = handle.value() + 1;
            if h > max_h { max_h = h; }
        }
        for br in document.block_records.iter() {
            let h = br.handle().value() + 1;
            if h > max_h { max_h = h; }
            // Also scan block entity and endblk entity handles:
            // these are written verbatim by write_block_begin/write_block_end
            // but are NOT part of document.entities(), so they would otherwise
            // be missed and cause alloc_handle() to re-issue their handle values.
            let h2 = br.block_entity_handle.value() + 1;
            if h2 > max_h { max_h = h2; }
            let h3 = br.block_end_handle.value() + 1;
            if h3 > max_h { max_h = h3; }
        }
        for ly in document.layers.iter() {
            let h = ly.handle().value() + 1;
            if h > max_h { max_h = h; }
        }
        for lt in document.line_types.iter() {
            let h = lt.handle().value() + 1;
            if h > max_h { max_h = h; }
        }
        for ts in document.text_styles.iter() {
            let h = ts.handle().value() + 1;
            if h > max_h { max_h = h; }
        }
        // Also scan the remaining table entries that were previously missed:
        // app_ids, dim_styles, views, vports, ucss
        for a in document.app_ids.iter() {
            let h = a.handle().value() + 1;
            if h > max_h { max_h = h; }
        }
        for ds in document.dim_styles.iter() {
            let h = ds.handle().value() + 1;
            if h > max_h { max_h = h; }
        }
        for v in document.views.iter() {
            let h = v.handle().value() + 1;
            if h > max_h { max_h = h; }
        }
        for vp in document.vports.iter() {
            let h = vp.handle().value() + 1;
            if h > max_h { max_h = h; }
        }
        for u in document.ucss.iter() {
            let h = u.handle().value() + 1;
            if h > max_h { max_h = h; }
        }

        Ok(Self {
            version,
            dxf_version,
            document,
            writer,
            output: Vec::with_capacity(64 * 1024),
            handle_map: Vec::with_capacity(1024),
            object_queue: VecDeque::new(),
            registered_handles: HashSet::new(),
            prev_handle: None,
            next_handle: None,
            next_alloc_handle: max_h,
            model_space_extents: None,
            sab_entries: Vec::new(),
            pending_has_ds_data: false,
            visited_objects: HashSet::new(),
            owner_overrides: std::collections::HashMap::new(),
            linetype_handles: std::collections::HashMap::new(),
            fidelity_errors: Vec::new(),
            encoding_ctx,
            plan: std::sync::Arc::new(
                crate::io::dwg::raw_passthrough::WriterPlan::default(),
            ),
            omitted_objects: Vec::new(),
            replayed_records: 0,
            rewritten_records: 0,
            pending_layer_handle: None,
        })
    }

    // ── Main entry point ────────────────────────────────────────────

    /// Write all objects and return `(output_bytes, handle_map, model_space_extents, sab_entries)`.
    ///
    /// For AC1027+, ACIS entities (3DSOLID, REGION, BODY) are written with
    /// `acis_empty=true` in the entity stream; their SAB binary data is
    /// collected into `sab_entries` for writing into the `AcDb:AcDsPrototype_1b`
    /// section.
    pub fn write(
        mut self,
    ) -> (
        Vec<u8>,
        Vec<(u64, u32)>,
        Option<BoundingBox3D>,
        Vec<(Handle, Vec<u8>)>,
        Vec<String>,
        crate::io::dwg::raw_passthrough::WriterReport,
    ) {
        // Compute the exact set of records that must be re-encoded. Any
        // unprovable dependency is a hard error: never silently fall back to
        // a full rewrite while claiming passthrough fidelity.
        // Build ONE immutable writer plan for the whole save. Every parallel
        // worker inherits it, so a modified entity can never replay the bytes
        // it replaced.
        if self.dxf_version == crate::types::DxfVersion::AC1018
            && !self.document.raw_object_records.is_empty()
        {
            match crate::io::dwg::raw_passthrough::plan(self.document) {
                Ok(plan) => {
                    if !plan.blocked.is_empty() {
                        self.fidelity_errors
                            .push(format!("raw passthrough blocked: {}", plan.blocked.join("; ")));
                    }
                    self.plan = std::sync::Arc::new(plan);
                }
                Err(e) => {
                    self.fidelity_errors
                        .push(format!("raw passthrough blocked: {e}"));
                    self.plan = std::sync::Arc::new(
                        crate::io::dwg::raw_passthrough::WriterPlan::default(),
                    );
                }
            }
        }

        // Compute model space extents for VPort view adjustment
        self.model_space_extents = self.compute_model_space_extents();

        // R2004+: 0x0DCA marker at the start
        if self.version.r2004_plus() {
            self.output.extend_from_slice(&0x0DCAi32.to_le_bytes());
        }

        // Enqueue root dictionary for later.
        // If the header handle is NULL (e.g., after a DWG read where the
        // header reader failed to parse handles), scan document.objects to
        // find the root dictionary (a Dictionary with owner == NULL).
        let mut root_dict_handle = self.document.header.named_objects_dict_handle;
        if root_dict_handle.is_null() {
            root_dict_handle = self.find_root_dict_handle();
        }
        if !root_dict_handle.is_null() {
            self.object_queue.push_back(root_dict_handle);
        }

        // ── Table controls ──────────────────────────────────────
        self.write_block_control();
        self.write_table_control(
            self.document.layers.handle(),
            common::OBJ_LAYER_CONTROL,
            &self.document.layers.iter().map(|l| l.handle).collect::<Vec<_>>(),
        );
        self.write_text_style_control();
        self.write_ltype_control();
        self.write_table_control(
            self.document.views.handle(),
            common::OBJ_VIEW_CONTROL,
            &self.document.views.iter().map(|v| v.handle).collect::<Vec<_>>(),
        );
        self.write_table_control(
            self.document.ucss.handle(),
            common::OBJ_UCS_CONTROL,
            &self.document.ucss.iter().map(|u| u.handle).collect::<Vec<_>>(),
        );
        self.write_table_control(
            self.document.vports.handle(),
            common::OBJ_VPORT_CONTROL,
            &self.document.vports.iter().map(|v| v.handle).collect::<Vec<_>>(),
        );
        self.write_table_control(
            self.document.app_ids.handle(),
            common::OBJ_APPID_CONTROL,
            &self.document.app_ids.iter().map(|a| a.handle).collect::<Vec<_>>(),
        );
        self.write_dimstyle_control();

        // R13-R2000 only: VPEntHdr control (viewport entity header table)
        if self.version.r13_15_only() {
            self.write_vpent_hdr_control();
        }

        // ── Table entries ───────────────────────────────────────
        self.write_layer_entries();
        self.write_text_style_entries();
        self.write_ltype_entries();
        self.write_view_entries();
        self.write_ucs_entries();
        self.write_vport_entries();
        self.write_appid_entries();
        self.write_dimstyle_entries();
        // Preserved records the semantic model cannot hold (duplicate-named
        // table entries and other unmodelled objects) are written verbatim.
        self.write_raw_only_records();
        if self.version.r13_15_only() {
            self.write_vx_entries();
        }

        // ── Block entities ──────────────────────────────────────
        self.write_block_entities();

        // ── Drain object queue ──────────────────────────────────
        self.write_objects();

        let (plan_replay, plan_rewrite, plan_new, plan_delete, _plan_blocked) = self.plan.counts();
        let _ = (plan_replay, plan_rewrite, plan_new, plan_delete);
        let mut rewrite_reasons: Vec<(u64, String)> = Vec::new();
        for (handle, action) in &self.plan.actions {
            if let crate::io::dwg::raw_passthrough::RecordAction::Rewrite(reason) = action {
                rewrite_reasons.push((*handle, reason.describe()));
            }
        }
        let report = crate::io::dwg::raw_passthrough::WriterReport {
            replayed: self.replayed_records,
            rewritten: self.rewritten_records,
            new_objects: plan_new,
            deleted: plan_delete,
            blocked: self.plan.blocked.clone(),
            omitted: self.omitted_objects.clone(),
            errors: self.fidelity_errors.clone(),
            rewrite_reasons,
        };
        crate::io::dwg::raw_passthrough::publish_writer_report(report.clone());
        (
            self.output,
            self.handle_map,
            self.model_space_extents,
            self.sab_entries,
            self.fidelity_errors,
            report,
        )
    }

    /// Whether this version stores ACIS data externally (AcDsPrototype_1b section)
    /// rather than inline in the entity stream.
    /// Currently disabled: always write inline because the DWG reader doesn't yet
    /// parse the AcDsPrototype_1b section, which causes ACIS data loss on read-back.
    fn needs_acds_section(&self) -> bool {
        // R2013+ stores ACIS (3DSOLID/REGION/BODY/SURFACE) geometry in the
        // AcDsPrototype_1b section rather than inline in the entity stream.
        self.version.r2013_plus(self.dxf_version)
    }

    /// Find the root dictionary handle by scanning document.objects.
    ///
    /// The root dictionary is a Dictionary with `owner == Handle::NULL`.
    /// If multiple candidates exist, prefer the one with the most entries.
    fn find_root_dict_handle(&self) -> Handle {
        let mut best_handle = Handle::NULL;
        let mut best_entry_count = 0usize;

        for (handle, obj) in &self.document.objects {
            if let crate::objects::ObjectType::Dictionary(dict) = obj {
                if dict.owner.is_null() {
                    if dict.entries.len() > best_entry_count
                        || (dict.entries.len() == best_entry_count
                            && handle.value() > best_handle.value())
                    {
                        best_handle = *handle;
                        best_entry_count = dict.entries.len();
                    }
                }
            }
        }

        best_handle
    }

    /// Compute the bounding box of all entities in the *Model_Space block.
    fn compute_model_space_extents(&self) -> Option<BoundingBox3D> {
        let ms_block = self.document.block_records.get("*Model_Space")?;
        let mut extents: Option<BoundingBox3D> = None;
        for eh in &ms_block.entity_handles {
            if let Some(&idx) = self.document.entity_index.get(eh) {
                let bbox = self.document.entities[idx].as_entity().bounding_box();
                extents = Some(match extents {
                    Some(existing) => existing.merge(&bbox),
                    None => bbox,
                });
            }
        }
        extents
    }

    // ── Table control writers ───────────────────────────────────────

    /// Generic table control object: type code, count, soft-owner handles.
    fn write_table_control(
        &mut self,
        table_handle: Handle,
        type_code: i16,
        entry_handles: &[Handle],
    ) {
        // A source file may contain table entries the semantic table cannot
        // model (duplicate names). Their records are replayed verbatim, so the
        // control must list them too — otherwise they would be orphaned.
        let mut owned: Vec<Handle> = entry_handles.to_vec();
        let raw_only = self.raw_only_for_control(type_code);
        owned.extend(raw_only);
        self.write_table_control_inner(table_handle, type_code, &owned);
    }

    /// A table control lists its entries; if any live entry has no source
    /// record (it was allocated after reading, e.g. a dimension text style),
    /// replaying the raw control would emit a stale owned list and strict
    /// readers (ACadSharp) cannot resolve the new entry by name. F-20-04.
    fn control_membership_missing_raw(&self, entry_handles: &[Handle]) -> bool {
        entry_handles
            .iter()
            .any(|handle| !self.document.raw_object_records.contains_key(handle))
    }

    fn write_table_control_inner(
        &mut self,
        table_handle: Handle,
        type_code: i16,
        entry_handles: &[Handle],
    ) {
        // Phase 10: replay every untouched table control. The planner links
        // control → entry structurally, so any membership change marks the
        // control dirty and this returns false. Defence in depth (F-20-04):
        // never replay a control whose live membership contains an entry that
        // has no source record.
        if !self.control_membership_missing_raw(entry_handles)
            && self.try_replay_raw(table_handle)
        {
            return;
        }
        // Owner is always 0 for table controls (owned by header)
        self.write_common_non_entity_data(
            type_code,
            table_handle,
            Handle::NULL,
            &[],
            &None,
        );

        // Entry count
        self.writer.write_bit_long(entry_handles.len() as i32);

        // Entry handles (soft ownership)
        for h in entry_handles {
            self.writer
                .write_handle(DwgReferenceType::SoftOwnership, h.value());
        }

        self.register_object(table_handle);
    }

    /// BLOCK_CONTROL — special: excludes *Model_Space and *Paper_Space
    /// from the count, writes them as hard-owner references at the end.
    fn write_block_control(&mut self) {
        let table_handle = self.document.block_records.handle();
        if self.try_replay_raw(table_handle) {
            return;
        }

        self.write_common_non_entity_data(
            common::OBJ_BLOCK_CONTROL,
            table_handle,
            Handle::NULL,
            &[],
            &None,
        );

        // Gather handles
        let mut regular: Vec<Handle> = Vec::new();
        let mut ms_handle = Handle::NULL;
        let mut ps_handle = Handle::NULL;

        for br in self.document.block_records.iter() {
            if br.name.eq_ignore_ascii_case("*Model_Space") {
                ms_handle = br.handle;
            } else if br.name.eq_ignore_ascii_case("*Paper_Space") {
                ps_handle = br.handle;
            } else {
                regular.push(br.handle);
            }
        }

        // Preserved block headers the model cannot hold are listed too, so
        // their replayed records stay owned instead of becoming orphans.
        for handle in self.raw_only_of_type(common::OBJ_BLOCK_HEADER) {
            regular.push(handle);
        }

        // Count excludes model/paper space
        self.writer.write_bit_long(regular.len() as i32);

        for h in &regular {
            self.writer
                .write_handle(DwgReferenceType::SoftOwnership, h.value());
        }

        // *Model_Space, *Paper_Space (hard owner)
        self.writer
            .write_handle(DwgReferenceType::HardOwnership, ms_handle.value());
        self.writer
            .write_handle(DwgReferenceType::HardOwnership, ps_handle.value());

        self.register_object(table_handle);
    }

    /// STYLE_CONTROL
    fn write_text_style_control(&mut self) {
        // Phase 10: an untouched control record replays byte for byte; a control
        // only becomes dirty when its entry list changed (the planner links
        // control → entry structurally). F-20-04: a newly installed style has no
        // source record, so the raw control would replay a stale owned list.
        let handles: Vec<Handle> = self
            .document
            .text_styles
            .iter()
            .map(|s| s.handle)
            .collect();
        if !self.control_membership_missing_raw(&handles)
            && self.try_replay_raw(self.document.text_styles.handle())
        {
            return;
        }
        self.write_table_control(
            self.document.text_styles.handle(),
            common::OBJ_STYLE_CONTROL,
            &handles,
        );
    }

    /// LTYPE_CONTROL — special: excludes ByLayer/ByBlock from count.
    fn write_ltype_control(&mut self) {
        // Phase 10: an untouched control record replays byte for byte; a control
        // only becomes dirty when its entry list changed (the planner links
        // control → entry structurally).
        if self.try_replay_raw(self.document.line_types.handle()) {
            return;
        }
        let table_handle = self.document.line_types.handle();
        self.write_common_non_entity_data(
            common::OBJ_LTYPE_CONTROL,
            table_handle,
            Handle::NULL,
            &[],
            &None,
        );

        let mut regular = Vec::new();
        let mut byblock_handle = Handle::NULL;
        let mut bylayer_handle = Handle::NULL;

        for lt in self.document.line_types.iter() {
            if lt.name.eq_ignore_ascii_case("ByBlock") {
                byblock_handle = lt.handle;
            } else if lt.name.eq_ignore_ascii_case("ByLayer") {
                bylayer_handle = lt.handle;
            } else {
                regular.push(lt.handle);
            }
        }

        self.writer.write_bit_long(regular.len() as i32);
        for h in &regular {
            self.writer
                .write_handle(DwgReferenceType::SoftOwnership, h.value());
        }
        // ByBlock, ByLayer (hard owner)
        self.writer
            .write_handle(DwgReferenceType::HardOwnership, byblock_handle.value());
        self.writer
            .write_handle(DwgReferenceType::HardOwnership, bylayer_handle.value());

        self.register_object(table_handle);
    }

    /// DIMSTYLE_CONTROL — special: has an extra undocumented byte in R2000+.
    fn write_dimstyle_control(&mut self) {
        // Phase 10: an untouched control record replays byte for byte; a control
        // only becomes dirty when its entry list changed (the planner links
        // control → entry structurally). F-20-04: same stale-owned-list guard as
        // the text style control for newly installed dimension styles.
        let table_handle = self.document.dim_styles.handle();
        let handles: Vec<Handle> = self
            .document
            .dim_styles
            .iter()
            .map(|d| d.handle)
            .collect();
        if !self.control_membership_missing_raw(&handles)
            && self.try_replay_raw(table_handle)
        {
            return;
        }

        self.write_common_non_entity_data(
            common::OBJ_DIMSTYLE_CONTROL,
            table_handle,
            Handle::NULL,
            &[],
            &None,
        );

        self.writer.write_bit_long(handles.len() as i32);

        // Undocumented byte in R2000+
        if self.version.r2000_plus() {
            self.writer.write_byte(0);
        }

        for h in &handles {
            self.writer
                .write_handle(DwgReferenceType::SoftOwnership, h.value());
        }

        self.register_object(table_handle);
    }

    /// VPENT_HDR_CONTROL — R13-R2000 only.
    /// Viewport entity header table control.
    /// The header section references this via hard-ownership handle.
    fn write_vpent_hdr_control(&mut self) {
        // Phase 10: an untouched control record replays byte for byte; a control
        // only becomes dirty when its entry list changed (the planner links
        // control → entry structurally).
        if self.try_replay_raw(self.document.vx_table.handle()) {
            return;
        }
        let table_handle = self.document.vx_table.handle();
        if table_handle.is_null() {
            return;
        }

        let mut handles = self.document.vx_control_entries.clone();
        for record in self.document.vx_table.iter() {
            if !handles.contains(&record.handle) {
                handles.push(record.handle);
            }
        }

        self.write_common_non_entity_data(
            common::OBJ_VPENT_HDR_CONTROL,
            table_handle,
            Handle::NULL,
            &[],
            &None,
        );
        self.writer.write_bit_short(handles.len() as i16);
        for handle in &handles {
            self.writer.write_handle(
                DwgReferenceType::SoftOwnership,
                handle.value(),
            );
        }
        self.register_object(table_handle);
    }

    // ── Table entry writers ─────────────────────────────────────────

    fn write_vx_entries(&mut self) {
        let entries: Vec<_> = self.document.vx_table.iter().cloned().collect();
        for entry in &entries {
            self.write_vx_entry(entry);
        }
    }

    fn write_vx_entry(&mut self, entry: &crate::tables::VxTableRecord) {
        self.write_common_non_entity_data(
            common::OBJ_VPENT_HDR,
            entry.handle,
            self.document.vx_table.handle(),
            &[],
            &None,
        );

        self.write_name("VX_ENTRY", entry.handle, &entry.name);
        self.writer.write_bit(entry.is_xref_reference);
        self.writer.write_bit_short(if entry.is_xref_resolved {
            256
        } else {
            0
        });
        self.writer.write_bit(entry.is_xref_dependent);
        self.writer.write_bit(entry.is_on);
        self.writer.write_handle(
            DwgReferenceType::HardPointer,
            entry.xref_handle.value(),
        );
        self.writer.write_handle(
            DwgReferenceType::SoftPointer,
            entry.viewport.value(),
        );
        self.writer.write_handle(
            DwgReferenceType::HardPointer,
            entry.previous_entry.value(),
        );
        self.register_object(entry.handle);
    }

    /// Raw-only records belonging to the table controlled by `control_type`.
    fn raw_only_for_control(&self, control_type: i16) -> Vec<Handle> {
        let entry_type = match control_type {
            common::OBJ_LAYER_CONTROL => common::OBJ_LAYER,
            common::OBJ_STYLE_CONTROL => common::OBJ_STYLE,
            common::OBJ_LTYPE_CONTROL => common::OBJ_LTYPE,
            common::OBJ_VIEW_CONTROL => common::OBJ_VIEW,
            common::OBJ_UCS_CONTROL => common::OBJ_UCS,
            common::OBJ_VPORT_CONTROL => common::OBJ_VPORT,
            common::OBJ_APPID_CONTROL => common::OBJ_APPID,
            common::OBJ_DIMSTYLE_CONTROL => common::OBJ_DIMSTYLE,
            common::OBJ_BLOCK_CONTROL => common::OBJ_BLOCK_HEADER,
            _ => return Vec::new(),
        };
        self.raw_only_of_type(entry_type)
    }

    /// Handles of preserved-but-unmodelled records of one object type. They are
    /// written verbatim and listed by their table control so nothing the source
    /// file contained is dropped.
    fn raw_only_of_type(&self, type_code: i16) -> Vec<Handle> {
        let mut handles: Vec<Handle> = self
            .document
            .raw_object_records
            .iter()
            .filter(|(handle, record)| {
                record.type_code == type_code
                    && self.plan.index.raw_only.contains(handle)
                    && !self.registered_handles.contains(&handle.value())
            })
            .map(|(handle, _)| *handle)
            .collect();
        handles.sort_by_key(|h| h.value());
        handles
    }

    /// Emit every preserved-but-unmodelled record exactly once.
    fn write_raw_only_records(&mut self) {
        let mut handles: Vec<Handle> = self.plan.index.raw_only.iter().copied().collect();
        handles.sort_by_key(|h| h.value());
        for handle in handles {
            if self.registered_handles.contains(&handle.value()) {
                continue;
            }
            if self.try_replay_raw(handle) {
                continue;
            }
            // Fall through: the record is kept in the document's own raw cache
            // only. Report it instead of dropping it silently.
            self.omitted_objects.push(format!(
                "{:#X}: preserved source record has no replayable bytes",
                handle.value()
            ));
        }
    }

    fn write_layer_entries(&mut self) {
        let entries: Vec<_> = self.document.layers.iter().map(|l| l.clone()).collect();
        for layer in &entries {
            self.write_layer(layer);
        }
    }

    fn write_layer(&mut self, layer: &crate::tables::Layer) {
        // Phase 9 P0-4: untouched symbol-table entries replay verbatim.
        if self.try_replay_raw(layer.handle) {
            return;
        }
        self.write_common_non_entity_data(
            common::OBJ_LAYER,
            layer.handle,
            self.document.layers.handle(),
            &[],
            &None,
        );

        // Entry name — strict name encoding (no \\U+ escapes in names)
        self.write_name("LAYER", layer.handle, &layer.name);

        // Xref-dependant bit
        self.write_xref_dependant_bit_value(layer.flags.xref_dependent);

        if self.version.r2000_plus() {
            let lw_index = layer.line_weight.to_dwg_index() as i16;
            let mut values: i16 = (lw_index & 0x1F) << 5; // lineweight in bits 5..9

            if layer.flags.frozen {
                values |= 0b0001;
            }
            // "off" flag goes in bit 1 (inverted: on → bit clear)
            if layer.flags.off {
                values |= 0b0010;
            }
            // frozen in new VP (bit 2) — always false for now
            // (LayerFlags doesn't expose a separate frozen_in_new_vp flag)
            if false {
                values |= 0b0100;
            }
            if layer.flags.locked {
                values |= 0b1000;
            }
            if layer.is_plottable {
                values |= 0b10000;
            }
            self.writer.write_bit_short(values);
        } else {
            self.writer.write_bit(layer.flags.frozen);
            self.writer.write_bit(layer.flags.off); // off flag (0=on, 1=off, same as R2000+)
            self.writer.write_bit(false); // frozen in new VP
            self.writer.write_bit(layer.flags.locked);
        }

        // Color (CMC)
        self.writer.write_cm_color(&layer.color);

        // External reference block handle
        self.writer
            .write_handle(DwgReferenceType::HardPointer, layer.xref_block_record_handle.value());

        if self.version.r2000_plus() {
            // Plotstyle handle
            self.writer
                .write_handle(DwgReferenceType::HardPointer, layer.plotstyle_handle.value());
        }

        if self.version.r2007_plus() {
            // Material handle
            let material = if self.is_writable_object(&layer.material) {
                layer.material
            } else {
                Handle::NULL
            };
            self.writer
                .write_handle(DwgReferenceType::HardPointer, material.value());
        }

        // Linetype handle — look up by name
        let lt_handle = self
            .document
            .line_types
            .get(&layer.line_type)
            .map(|lt| lt.handle)
            .unwrap_or(Handle::NULL);
        self.writer
            .write_handle(DwgReferenceType::HardPointer, lt_handle.value());

        if self.version.r2013_plus(self.dxf_version) {
            self.writer
                .write_handle(DwgReferenceType::HardPointer, 0);
        }

        self.register_object(layer.handle);
    }

    fn write_text_style_entries(&mut self) {
        let entries: Vec<_> = self
            .document
            .text_styles
            .iter()
            .map(|s| s.clone())
            .collect();
        for style in &entries {
            self.write_text_style(style);
        }
    }

    fn write_text_style(&mut self, style: &crate::tables::TextStyle) {
        // Phase 9 P0-4: untouched symbol-table entries replay verbatim.
        if self.try_replay_raw(style.handle) {
            return;
        }
        let anno = self.annotative_eed_block(style.annotative);
        self.write_common_non_entity_data_eed(
            common::OBJ_STYLE,
            style.handle,
            self.document.text_styles.handle(),
            &[],
            &None,
            anno,
        );

        // Entry name — strict name encoding (no \\U+ escapes in names)
        self.write_name("STYLE", style.handle, &style.name);

        // Xref-dependant: an xref-dependent style keeps its flag (and the
        // external reference block pointer); writing a hardcoded "false"
        // silently converted such a style into a local one on every save.
        self.write_xref_dependant_bit_value(style.xref_dependent);

        // Shape file flag
        self.writer.write_bit(style.is_shape_file);
        // Vertical flag
        self.writer.write_bit(style.is_vertical);

        // Fixed height
        self.writer.write_bit_double(style.height);
        // Width factor
        self.writer.write_bit_double(style.width_factor);
        // Oblique angle
        self.writer.write_bit_double(style.oblique_angle);
        // Generation (mirror flags)
        self.writer.write_byte(0);
        // Last height (must be > 0; use effective_last_height)
        self.writer.write_bit_double(style.effective_last_height());
        // Font name
        let font_encoding = self.encoding_ctx.target_encoding;
        if self.dxf_version <= crate::types::DxfVersion::AC1018 {
            let font = match validate_font_name(&style.font_file, font_encoding, FontKind::Shx) {
                Ok(name) => name,
                Err(reason) => {
                    self.fidelity_errors.push(format!(
                        "STYLE handle {:#X} cannot be written: SHX {reason}",
                        style.handle.value()
                    ));
                    String::new()
                }
            };
            let big = match validate_font_name(&style.big_font_file, font_encoding, FontKind::BigFont) {
                Ok(name) => name,
                Err(reason) => {
                    self.fidelity_errors.push(format!(
                        "STYLE handle {:#X} cannot be written: BigFont {reason}",
                        style.handle.value()
                    ));
                    String::new()
                }
            };
            self.writer.write_variable_text(&font);
            self.writer.write_variable_text(&big);
        } else {
            self.writer.write_variable_text(&style.font_file);
            self.writer.write_variable_text(&style.big_font_file);
        }

        // External reference block handle (hard pointer). Only xref-dependent
        // styles reference a block; everything else is null.
        let xref_block = if style.xref_dependent {
            style
                .xref_block_handle
                .map(|handle| handle.value())
                .unwrap_or(0)
        } else {
            0
        };
        self.writer
            .write_handle(DwgReferenceType::HardPointer, xref_block);

        self.register_object(style.handle);
    }

    fn write_ltype_entries(&mut self) {
        let entries: Vec<_> = self
            .document
            .line_types
            .iter()
            .map(|lt| lt.clone())
            .collect();
        for lt in &entries {
            self.write_line_type(lt);
        }
    }

    fn write_line_type(&mut self, ltype: &crate::tables::LineType) {
        // Phase 9 P0-4: untouched symbol-table entries replay verbatim.
        if self.try_replay_raw(ltype.handle) {
            return;
        }
        self.write_common_non_entity_data(
            common::OBJ_LTYPE,
            ltype.handle,
            self.document.line_types.handle(),
            &[],
            &None,
        );

        // Entry name
        self.write_name("LTYPE", ltype.handle, &ltype.name);
        // Xref-dependent flag — preserve the value read from the source DWG
        // instead of unconditionally writing false (round-trip fidelity).
        self.write_xref_dependant_bit_value(ltype.xref_dependent);
        // Description
        self.writer.write_variable_text(&ltype.description);
        // Pattern length
        self.writer.write_bit_double(ltype.pattern_length);
        // Alignment
        self.writer.write_byte(b'A');
        // Num dashes
        self.writer.write_byte(ltype.elements.len() as u8);

        let unicode_text = self.version.r2007_plus();
        let mut text_area = if unicode_text {
            ltype
                .elements
                .iter()
                .any(|seg| seg.complex.as_ref().is_some_and(|cx| cx.is_text()))
                .then(|| vec![0u8; 512])
        } else {
            Some(vec![0u8; 256])
        };
        let mut text_cursor = if self.dxf_version <= DxfVersion::AC1014 {
            1usize
        } else {
            0usize
        };
        let mut shape_numbers = Vec::with_capacity(ltype.elements.len());
        let mut shape_flags = Vec::with_capacity(ltype.elements.len());

        for seg in &ltype.elements {
            let c = seg.complex.as_ref().filter(|cx| {
                cx.is_text() || cx.shape_number().unwrap_or(0) != 0 || !cx.style_handle.is_null()
            });
            let flags = if let Some(ref cx) = c {
                let mut f: i16 = 0;
                if cx.is_absolute_rotation() { f |= 0x01; }
                if cx.is_text() { f |= 0x02; }
                if cx.is_shape() { f |= 0x04; }
                f
            } else {
                0
            };
            shape_flags.push(flags);

            let mut shape_number = c.and_then(|cx| cx.shape_number()).unwrap_or(0);
            if let (Some(cx), Some(area)) = (c, text_area.as_mut()) {
                if let Some(text) = cx.text().filter(|text| !text.is_empty()) {
                    let bytes = if unicode_text {
                        text.encode_utf16()
                            .flat_map(u16::to_le_bytes)
                            .collect::<Vec<_>>()
                    } else {
                        self.writer.encode_legacy_text(text)
                    };
                    let terminator_len = if unicode_text { 2 } else { 1 };
                    if text_cursor + bytes.len() + terminator_len <= area.len() {
                        shape_number = text_cursor as i16;
                        area[text_cursor..text_cursor + bytes.len()].copy_from_slice(&bytes);
                        text_cursor += bytes.len() + terminator_len;
                    } else {
                        shape_number = 0;
                    }
                }
            }
            shape_numbers.push(shape_number);
        }

        for ((seg, shape_number), flags) in ltype
            .elements
            .iter()
            .zip(shape_numbers)
            .zip(shape_flags)
        {
            let c = seg.complex.as_ref().filter(|cx| {
                cx.is_text() || cx.shape_number().unwrap_or(0) != 0 || !cx.style_handle.is_null()
            });
            self.writer.write_bit_double(seg.length);
            self.writer.write_bit_short(shape_number);
            self.writer.write_raw_double(c.map_or(0.0, |cx| cx.offset[0]));
            self.writer.write_raw_double(c.map_or(0.0, |cx| cx.offset[1]));
            self.writer.write_bit_double(c.map_or(1.0, |cx| cx.scale));
            self.writer.write_bit_double(c.map_or(0.0, |cx| cx.rotation));
            self.writer.write_bit_short(flags);
        }

        // R2004- always carries 256 encoded bytes. R2007+ carries 512
        // UTF-16LE bytes only when at least one text segment exists.
        if let Some(area) = text_area {
            for byte in area {
                self.writer.write_byte(byte);
            }
        }

        // External reference block handle
        self.writer
            .write_handle(DwgReferenceType::HardPointer, 0);

        // Shape file handles for each segment
        for seg in &ltype.elements {
            let sh = seg.complex.as_ref().map_or(0, |cx| cx.style_handle.value());
            self.writer
                .write_handle(DwgReferenceType::HardPointer, sh);
        }

        self.register_object(ltype.handle);
    }

    fn write_view_entries(&mut self) {
        let entries: Vec<_> = self.document.views.iter().map(|v| v.clone()).collect();
        for view in &entries {
            self.write_view(view);
        }
    }

    fn write_view(&mut self, view: &crate::tables::View) {
        // Phase 9 P0-4: untouched symbol-table entries replay verbatim.
        if self.try_replay_raw(view.handle) {
            return;
        }
        self.write_common_non_entity_data(
            common::OBJ_VIEW,
            view.handle,
            self.document.views.handle(),
            &[],
            &None,
        );

        self.write_name("VIEW", view.handle, &view.name);
        self.write_xref_table_flags(
            view.xref_reference,
            view.xref_resolved,
            view.xref_dependent,
        );

        self.writer.write_bit_double(view.height);
        self.writer.write_bit_double(view.width);
        self.writer
            .write_2raw_double(crate::types::Vector2 { x: view.center.x, y: view.center.y });
        self.writer.write_3bit_double(view.target);
        self.writer.write_3bit_double(view.direction);
        self.writer.write_bit_double(view.twist_angle);
        self.writer.write_bit_double(view.lens_length);
        self.writer.write_bit_double(view.front_clip);
        self.writer.write_bit_double(view.back_clip);

        // View mode (4 bits)
        self.writer.write_bit(view.perspective);
        self.writer.write_bit(view.front_clipping);
        self.writer.write_bit(view.back_clipping);
        self.writer.write_bit(view.front_clip_at_eye);

        if self.version.r2000_plus() {
            self.writer.write_byte(view.render_mode.to_value() as u8);
        }

        if self.version.r2007_plus() {
            self.writer.write_bit(view.use_default_lights);
            self.writer.write_byte(view.default_lighting_type as u8);
            self.writer.write_bit_double(view.brightness);
            self.writer.write_bit_double(view.contrast);
            self.writer.write_cm_color(&view.ambient_color);
        }

        self.writer.write_bit(view.paper_space);

        if self.version.r2000_plus() {
            self.writer.write_bit(view.ucs_associated);
            if view.ucs_associated {
                self.writer.write_3bit_double(view.ucs_origin);
                self.writer.write_3bit_double(view.ucs_x_axis);
                self.writer.write_3bit_double(view.ucs_y_axis);
                self.writer.write_bit_double(view.ucs_elevation);
                self.writer.write_bit_short(view.ucs_ortho_type);
            }
        }

        if self.version.r2007_plus() {
            self.writer.write_bit(view.camera_plottable);
        }

        self.writer
            .write_handle(DwgReferenceType::HardPointer, view.xref_handle.value());

        if self.version.r2007_plus() {
            self.writer
                .write_handle(DwgReferenceType::SoftPointer, view.background_handle.value());
            self.writer
                .write_handle(DwgReferenceType::HardPointer, view.visual_style_handle.value());
            self.writer
                .write_handle(DwgReferenceType::HardOwnership, view.sun_handle.value());
        }

        if self.version.r2000_plus() && view.ucs_associated {
            self.writer
                .write_handle(DwgReferenceType::HardPointer, view.base_ucs_handle.value());
            self.writer
                .write_handle(DwgReferenceType::HardPointer, view.named_ucs_handle.value());
        }

        if self.version.r2007_plus() {
            self.writer
                .write_handle(DwgReferenceType::SoftPointer, view.live_section_handle.value());
        }

        self.register_object(view.handle);
    }

    fn write_ucs_entries(&mut self) {
        let entries: Vec<_> = self.document.ucss.iter().map(|u| u.clone()).collect();
        for ucs in &entries {
            self.write_ucs(ucs);
        }
    }

    fn write_ucs(&mut self, ucs: &crate::tables::Ucs) {
        // Phase 9 P0-4: untouched symbol-table entries replay verbatim.
        if self.try_replay_raw(ucs.handle) {
            return;
        }
        self.write_common_non_entity_data(
            common::OBJ_UCS,
            ucs.handle,
            self.document.ucss.handle(),
            &[],
            &None,
        );

        self.write_name("UCS", ucs.handle, &ucs.name);
        self.write_xref_table_flags(
            ucs.xref_reference,
            ucs.xref_resolved,
            ucs.xref_dependent,
        );

        self.writer.write_3bit_double(ucs.origin);
        self.writer.write_3bit_double(ucs.x_axis);
        self.writer.write_3bit_double(ucs.y_axis);

        if self.version.r2000_plus() {
            self.writer.write_bit_double(ucs.elevation);
            self.writer.write_bit_short(ucs.ortho_view_type);
            self.writer.write_bit_short(ucs.ortho_type);
        }

        self.writer
            .write_handle(DwgReferenceType::HardPointer, ucs.xref_handle.value());

        if self.version.r2000_plus() {
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ucs.base_ucs_handle.value());
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ucs.named_ucs_handle.value());
        }

        self.register_object(ucs.handle);
    }

    fn write_vport_entries(&mut self) {
        let mut entries: Vec<_> = self
            .document
            .vports
            .iter()
            .map(|v| v.clone())
            .collect();

        // If model space extents were computed and VPort has default view
        // settings that would miss the entities, apply a "zoom extents"
        // so entities are visible when the file is first opened.
        if let Some(ref ext) = self.model_space_extents {
            let center = ext.center();
            let ext_height = ext.max.y - ext.min.y;
            let ext_width = ext.max.x - ext.min.x;

            for vp in &mut entries {
                if vp.name == "*Active" {
                    let ar = if vp.aspect_ratio > 0.0 {
                        vp.aspect_ratio
                    } else {
                        1.0
                    };
                    // Only apply the zoom-extents fix when this viewport's
                    // CURRENT view would MISS the geometry (a default / empty
                    // view). A real saved view is left untouched — crucially,
                    // each pane of a tiled model layout is stored as its own
                    // duplicate `*Active` entry with a distinct view, and
                    // overwriting them all here would collapse every pane to
                    // the same camera.
                    let half_h = vp.view_height.abs() / 2.0;
                    let half_w = half_h * ar;
                    // view_center is in DCS — the view plane rotated by the
                    // view twist. The WCS center is view_target plus the
                    // center rotated back by the twist (Rz(-twist)); using the
                    // raw view_center here would misjudge any twisted view as
                    // "missing" the geometry and then clobber it.
                    let (sin_t, cos_t) = vp.view_twist.sin_cos();
                    let cx = vp.view_target.x + cos_t * vp.view_center.x
                        + sin_t * vp.view_center.y;
                    let cy = vp.view_target.y - sin_t * vp.view_center.x
                        + cos_t * vp.view_center.y;
                    let overlaps = cx + half_w >= ext.min.x
                        && cx - half_w <= ext.max.x
                        && cy + half_h >= ext.min.y
                        && cy - half_h <= ext.max.y;
                    if !overlaps {
                        // Ensure the full extents fit, with 10% margin.
                        let vh = (ext_height.max(ext_width / ar)) * 1.1;
                        vp.view_height = if vh > 0.0 { vh } else { 10.0 };
                        // Store the WCS extents center back in DCS: keep
                        // view_target at the origin and rotate the center by
                        // the twist (Rz(+twist)) so the reader folds it back to
                        // the WCS center instead of double-rotating it.
                        vp.view_target = crate::types::Vector3::ZERO;
                        vp.view_center = Vector2::new(
                            cos_t * center.x - sin_t * center.y,
                            sin_t * center.x + cos_t * center.y,
                        );
                    }
                }
            }
        }

        for vp in &entries {
            self.write_vport(vp);
        }
    }

    fn write_vport(&mut self, vport: &crate::tables::VPort) {
        // An untouched VPORT replays byte for byte. When the model changed the
        // viewport entry is prepared from freshly computed extents above and
        // the planner marks it dirty, so this returns false and the semantic
        // writer emits the updated view.
        if self.try_replay_raw(vport.handle) {
            return;
        }
        self.write_common_non_entity_data(
            common::OBJ_VPORT,
            vport.handle,
            self.document.vports.handle(),
            &[],
            &None,
        );

        // Common: Entry name TV 2
        self.write_name("VPORT", vport.handle, &vport.name);
        self.write_xref_table_flags(
            vport.xref_reference,
            vport.xref_resolved,
            vport.xref_dependent,
        );

        // View height BD 40
        self.writer.write_bit_double(vport.view_height);
        // Aspect ratio BD 41 — DWG stores aspect_ratio * view_height
        // (R13 quirk; reader divides by view_height to get actual ratio)
        self.writer
            .write_bit_double(vport.aspect_ratio * vport.view_height);
        // View Center 2RD 12
        self.writer
            .write_2raw_double(crate::types::Vector2 {
                x: vport.view_center.x,
                y: vport.view_center.y,
            });
        // View target 3BD 17
        self.writer.write_3bit_double(vport.view_target);
        // View dir 3BD 16
        self.writer.write_3bit_double(vport.view_direction);
        // View twist BD 51
        self.writer.write_bit_double(vport.view_twist);
        // Lens length BD 42
        self.writer.write_bit_double(vport.lens_length);
        // Front clip BD 43
        self.writer.write_bit_double(vport.front_clip);
        // Back clip BD 44
        self.writer.write_bit_double(vport.back_clip);

        // View mode X 71 — 4 bits: 0123
        self.writer.write_bit(vport.perspective);
        self.writer.write_bit(vport.front_clipping);
        self.writer.write_bit(vport.back_clipping);
        self.writer.write_bit(vport.front_clip_at_eye);

        // R2000+: Render Mode RC 281
        if self.version.r2000_plus() {
            self.writer.write_byte(vport.render_mode.to_value() as u8);
        }

        // R2007+: lighting
        if self.version.r2007_plus() {
            // Use default lights B 292
            self.writer.write_bit(vport.use_default_lights);
            // Default lighting type RC 282
            self.writer.write_byte(vport.default_lighting_type as u8);
            // Brightness BD 141
            self.writer.write_bit_double(vport.brightness);
            // Contrast BD 142
            self.writer.write_bit_double(vport.contrast);
            // Ambient Color CMC 63
            self.writer.write_cm_color(&vport.ambient_color);
        }

        // Common: Lower left 2RD 10
        self.writer
            .write_2raw_double(crate::types::Vector2 {
                x: vport.lower_left.x,
                y: vport.lower_left.y,
            });
        // Common: Upper right 2RD 11
        self.writer
            .write_2raw_double(crate::types::Vector2 {
                x: vport.upper_right.x,
                y: vport.upper_right.y,
            });

        // UCSFOLLOW B 71
        self.writer.write_bit(vport.ucsfollow);
        // Circle zoom BS 72
        self.writer.write_bit_short(vport.circle_zoom);
        // Fast zoom B 73
        self.writer.write_bit(vport.fast_zoom);
        // UCSICON X 74 — 2 individual bits
        self.writer.write_bit(vport.ucsicon_lower);
        self.writer.write_bit(vport.ucsicon_origin);
        // Grid on/off B 76
        self.writer.write_bit(vport.grid_on);
        // Grid spacing 2RD 15
        self.writer
            .write_2raw_double(crate::types::Vector2 {
                x: vport.grid_spacing.x,
                y: vport.grid_spacing.y,
            });
        // Snap on/off B 75
        self.writer.write_bit(vport.snap_on);
        // Snap style B 77
        self.writer.write_bit(vport.snap_style);
        // Snap isopair BS 78
        self.writer.write_bit_short(vport.snap_isopair);
        // Snap rot BD 50
        self.writer.write_bit_double(vport.snap_rotation);
        // Snap base 2RD 13
        self.writer
            .write_2raw_double(crate::types::Vector2 {
                x: vport.snap_base.x,
                y: vport.snap_base.y,
            });
        // Snap spacing 2RD 14
        self.writer
            .write_2raw_double(crate::types::Vector2 {
                x: vport.snap_spacing.x,
                y: vport.snap_spacing.y,
            });

        // R2000+
        if self.version.r2000_plus() {
            self.writer.write_bit(vport.ucs_at_origin);
            self.writer.write_bit(vport.ucs_per_viewport);
            self.writer.write_3bit_double(vport.ucs_origin);
            self.writer.write_3bit_double(vport.ucs_x_axis);
            self.writer.write_3bit_double(vport.ucs_y_axis);
            self.writer.write_bit_double(vport.ucs_elevation);
            self.writer.write_bit_short(vport.ucs_ortho_type);
        }

        // R2007+
        if self.version.r2007_plus() {
            // Grid flags BS 60 — adaptive grid enabled
            self.writer.write_bit_short(vport.grid_flags.to_bits());
            // Grid major BS 61
            self.writer.write_bit_short(vport.grid_major);
        }

        // Common: External reference block handle (hard pointer)
        self.writer.write_handle(
            DwgReferenceType::HardPointer,
            vport.xref_handle.value(),
        );

        // R2007+
        if self.version.r2007_plus() {
            // Background handle H 332 soft pointer (code 4)
            self.writer.write_handle(
                DwgReferenceType::SoftPointer,
                vport.background_handle.value(),
            );
            // Visual Style handle H 348 hard pointer (code 5)
            self.writer.write_handle(
                DwgReferenceType::HardPointer,
                vport.visual_style_handle.value(),
            );
            // Sun handle H 361 hard owner (code 3)
            self.writer.write_handle(
                DwgReferenceType::HardOwnership,
                vport.sun_handle.value(),
            );
        }

        // R2000+
        if self.version.r2000_plus() {
            // Named UCS Handle H 345 hard pointer
            self.writer.write_handle(
                DwgReferenceType::HardPointer,
                vport.named_ucs_handle.value(),
            );
            // Base UCS Handle H 346 hard pointer
            self.writer.write_handle(
                DwgReferenceType::HardPointer,
                vport.base_ucs_handle.value(),
            );
        }

        self.register_object(vport.handle);
    }

    fn write_appid_entries(&mut self) {
        let entries: Vec<_> = self
            .document
            .app_ids
            .iter()
            .map(|a| a.clone())
            .collect();
        for app in &entries {
            self.write_appid(app);
        }
    }

    fn write_appid(&mut self, app: &crate::tables::AppId) {
        // Phase 9 P0-4: untouched symbol-table entries replay verbatim.
        if self.try_replay_raw(app.handle) {
            return;
        }
        self.write_common_non_entity_data(
            common::OBJ_APPID,
            app.handle,
            self.document.app_ids.handle(),
            &[],
            &None,
        );

        // Sanitize name: strip control chars and forbidden symbol table characters
        let name: String = app.name.chars()
            .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '/' | '\\' | '"' | ':' | ';' | '?' | '*' | '|' | ',' | '=' | '`'))
            .collect();
        self.write_name("APPID", app.handle, &name);
        self.write_xref_dependant_bit();

        // Unknown byte (group 71)
        self.writer.write_byte(0);

        // External reference block handle
        self.writer
            .write_handle(DwgReferenceType::HardPointer, 0);

        self.register_object(app.handle);
    }

    fn write_dimstyle_entries(&mut self) {
        let entries: Vec<_> = self
            .document
            .dim_styles
            .iter()
            .map(|d| d.clone())
            .collect();
        for ds in &entries {
            self.write_dimstyle(ds);
        }
    }

    fn write_dimstyle(&mut self, ds: &crate::tables::DimStyle) {
        // Phase 9 P0-4: untouched symbol-table entries replay verbatim.
        if self.try_replay_raw(ds.handle) {
            return;
        }
        let dimclrd_color = ds
            .dimclrd_true_color
            .unwrap_or_else(|| crate::types::Color::from_index(ds.dimclrd));
        let dimclre_color = ds
            .dimclre_true_color
            .unwrap_or_else(|| crate::types::Color::from_index(ds.dimclre));
        let dimclrt_color = ds
            .dimclrt_true_color
            .unwrap_or_else(|| crate::types::Color::from_index(ds.dimclrt));
        let dimtfillclr_color = ds
            .dimtfillclr_true_color
            .unwrap_or_else(|| crate::types::Color::from_index(ds.dimtfillclr));
        let anno = self.annotative_eed_block(ds.annotative);
        self.write_common_non_entity_data_eed(
            common::OBJ_DIMSTYLE,
            ds.handle,
            self.document.dim_styles.handle(),
            &[],
            &None,
            anno,
        );

        // Common: Entry name TV 2 — strict name encoding
        self.write_name("DIMSTYLE", ds.handle, &ds.name);
        self.write_xref_table_flags(
            ds.xref_reference,
            ds.xref_resolved,
            ds.xref_dependent,
        );

        // ── R13/R14 Only: DimStyle fields ───────────────────────────
        // These fields are ONLY written for R13/R14 (not R2000+).
        // Field order matches C# ACadSharp writeDimensionStyle() R13_14Only block.
        if self.version.r13_14_only() {
            // DIMTOL B 71
            self.writer.write_bit(ds.dimtol);
            // DIMLIM B 72
            self.writer.write_bit(ds.dimlim);
            // DIMTIH B 73
            self.writer.write_bit(ds.dimtih);
            // DIMTOH B 74
            self.writer.write_bit(ds.dimtoh);
            // DIMSE1 B 75
            self.writer.write_bit(ds.dimse1);
            // DIMSE2 B 76
            self.writer.write_bit(ds.dimse2);
            // DIMALT B 170
            self.writer.write_bit(ds.dimalt);
            // DIMTOFL B 172
            self.writer.write_bit(ds.dimtofl);
            // DIMSAH B 173
            self.writer.write_bit(ds.dimsah);
            // DIMTIX B 174
            self.writer.write_bit(ds.dimtix);
            // DIMSOXD B 175
            self.writer.write_bit(ds.dimsoxd);
            // DIMALTD RC 171
            self.writer.write_byte(ds.dimaltd as u8);
            // DIMZIN RC 78
            self.writer.write_byte(ds.dimzin as u8);
            // DIMSD1 B 281
            self.writer.write_bit(ds.dimsd1);
            // DIMSD2 B 282
            self.writer.write_bit(ds.dimsd2);
            // DIMTOLJ RC 283
            self.writer.write_byte(ds.dimtolj as u8);
            // DIMJUST RC 280
            self.writer.write_byte(ds.dimjust as u8);
            // DIMFIT RC 287
            self.writer.write_byte(ds.dimfit as u8);
            // DIMUPT B 288
            self.writer.write_bit(ds.dimupt);
            // DIMTZIN RC 284
            self.writer.write_byte(ds.dimtzin as u8);
            // DIMALTZ RC 285
            self.writer.write_byte(ds.dimaltz as u8);
            // DIMALTTZ RC 286
            self.writer.write_byte(ds.dimalttz as u8);
            // DIMTAD RC 77
            self.writer.write_byte(ds.dimtad as u8);
            // DIMUNIT BS 270
            self.writer.write_bit_short(ds.dimunit);
            // DIMAUNIT BS 275
            self.writer.write_bit_short(ds.dimaunit);
            // DIMDEC BS 271
            self.writer.write_bit_short(ds.dimdec);
            // DIMTDEC BS 272
            self.writer.write_bit_short(ds.dimtdec);
            // DIMALTU BS 273
            self.writer.write_bit_short(ds.dimaltu);
            // DIMALTTD BS 274
            self.writer.write_bit_short(ds.dimalttd);
            // DIMSCALE BD 40
            self.writer.write_bit_double(ds.dimscale);
            // DIMASZ BD 41
            self.writer.write_bit_double(ds.dimasz);
            // DIMEXO BD 42
            self.writer.write_bit_double(ds.dimexo);
            // DIMDLI BD 43
            self.writer.write_bit_double(ds.dimdli);
            // DIMEXE BD 44
            self.writer.write_bit_double(ds.dimexe);
            // DIMRND BD 45
            self.writer.write_bit_double(ds.dimrnd);
            // DIMDLE BD 46
            self.writer.write_bit_double(ds.dimdle);
            // DIMTP BD 47
            self.writer.write_bit_double(ds.dimtp);
            // DIMTM BD 48
            self.writer.write_bit_double(ds.dimtm);
            // DIMTXT BD 140
            self.writer.write_bit_double(ds.dimtxt);
            // DIMCEN BD 141
            self.writer.write_bit_double(ds.dimcen);
            // DIMTSZ BD 142
            self.writer.write_bit_double(ds.dimtsz);
            // DIMALTF BD 143
            self.writer.write_bit_double(ds.dimaltf);
            // DIMLFAC BD 144
            self.writer.write_bit_double(ds.dimlfac);
            // DIMTVP BD 145
            self.writer.write_bit_double(ds.dimtvp);
            // DIMTFAC BD 146
            self.writer.write_bit_double(ds.dimtfac);
            // DIMGAP BD 147
            self.writer.write_bit_double(ds.dimgap);
            // DIMPOST T 3
            self.writer.write_variable_text(&ds.dimpost);
            // DIMAPOST T 4
            self.writer.write_variable_text(&ds.dimapost);
            // DIMBLK T 5
            self.writer.write_variable_text(&ds.dimblk_name);
            // DIMBLK1 T 6
            self.writer.write_variable_text(&ds.dimblk1_name);
            // DIMBLK2 T 7
            self.writer.write_variable_text(&ds.dimblk2_name);
            // DIMCLRD BS 176
            self.writer.write_cm_color(&dimclrd_color);
            // DIMCLRE BS 177
            self.writer.write_cm_color(&dimclre_color);
            // DIMCLRT BS 178
            self.writer.write_cm_color(&dimclrt_color);
        }

        // ── R2000+ DimStyle fields ──────────────────────────────────
        // Field order, data types, and version guards match C# ACadSharp
        // DwgObjectWriter.writeDimensionStyle() exactly.
        if self.version.r2000_plus() {
            // DIMPOST TV 3
            self.writer.write_variable_text(&ds.dimpost);
            // DIMAPOST TV 4
            self.writer.write_variable_text(&ds.dimapost);
            // DIMSCALE BD 40
            self.writer.write_bit_double(ds.dimscale);
            // DIMASZ BD 41
            self.writer.write_bit_double(ds.dimasz);
            // DIMEXO BD 42
            self.writer.write_bit_double(ds.dimexo);
            // DIMDLI BD 43
            self.writer.write_bit_double(ds.dimdli);
            // DIMEXE BD 44
            self.writer.write_bit_double(ds.dimexe);
            // DIMRND BD 45
            self.writer.write_bit_double(ds.dimrnd);
            // DIMDLE BD 46
            self.writer.write_bit_double(ds.dimdle);
            // DIMTP BD 47
            self.writer.write_bit_double(ds.dimtp);
            // DIMTM BD 48
            self.writer.write_bit_double(ds.dimtm);
        }

        // R2007+
        if self.version.r2007_plus() {
            // DIMFXL BD 49
            self.writer.write_bit_double(ds.dimfxl);
            // DIMJOGANG BD 50 — clamp to valid range [5°..90°]
            self.writer.write_bit_double(ds.dimjogang.clamp(0.0872665, 1.5708));
            // DIMTFILL BS 69
            self.writer.write_bit_short(ds.dimtfill);
            // DIMTFILLCLR CMC 70
            self.writer.write_cm_color(&dimtfillclr_color);
        }

        // R2000+
        if self.version.r2000_plus() {
            // DIMTOL B 71
            self.writer.write_bit(ds.dimtol);
            // DIMLIM B 72
            self.writer.write_bit(ds.dimlim);
            // DIMTIH B 73
            self.writer.write_bit(ds.dimtih);
            // DIMTOH B 74
            self.writer.write_bit(ds.dimtoh);
            // DIMSE1 B 75
            self.writer.write_bit(ds.dimse1);
            // DIMSE2 B 76
            self.writer.write_bit(ds.dimse2);
            // DIMTAD BS 77
            self.writer.write_bit_short(ds.dimtad);
            // DIMZIN BS 78
            self.writer.write_bit_short(ds.dimzin);
            // DIMAZIN BS 79
            self.writer.write_bit_short(ds.dimazin);
        }

        // R2007+
        if self.version.r2007_plus() {
            // DIMARCSYM BS 90
            self.writer.write_bit_short(ds.dimarcsym);
        }

        // R2000+
        if self.version.r2000_plus() {
            // DIMTXT BD 140
            self.writer.write_bit_double(ds.dimtxt);
            // DIMCEN BD 141
            self.writer.write_bit_double(ds.dimcen);
            // DIMTSZ BD 142
            self.writer.write_bit_double(ds.dimtsz);
            // DIMALTF BD 143
            self.writer.write_bit_double(ds.dimaltf);
            // DIMLFAC BD 144
            self.writer.write_bit_double(ds.dimlfac);
            // DIMTVP BD 145
            self.writer.write_bit_double(ds.dimtvp);
            // DIMTFAC BD 146
            self.writer.write_bit_double(ds.dimtfac);
            // DIMGAP BD 147
            self.writer.write_bit_double(ds.dimgap);
            // DIMALTRND BD 148
            self.writer.write_bit_double(ds.dimaltrnd);
            // DIMALT B 170
            self.writer.write_bit(ds.dimalt);
            // DIMALTD BS 171
            self.writer.write_bit_short(ds.dimaltd);
            // DIMTOFL B 172
            self.writer.write_bit(ds.dimtofl);
            // DIMSAH B 173
            self.writer.write_bit(ds.dimsah);
            // DIMTIX B 174
            self.writer.write_bit(ds.dimtix);
            // DIMSOXD B 175
            self.writer.write_bit(ds.dimsoxd);
            // DIMCLRD BS 176
            self.writer.write_cm_color(&dimclrd_color);
            // DIMCLRE BS 177
            self.writer.write_cm_color(&dimclre_color);
            // DIMCLRT BS 178
            self.writer.write_cm_color(&dimclrt_color);
            // DIMADEC BS 179
            self.writer.write_bit_short(ds.dimadec);
            // DIMDEC BS 271
            self.writer.write_bit_short(ds.dimdec);
            // DIMTDEC BS 272
            self.writer.write_bit_short(ds.dimtdec);
            // DIMALTU BS 273
            self.writer.write_bit_short(ds.dimaltu);
            // DIMALTTD BS 274
            self.writer.write_bit_short(ds.dimalttd);
            // DIMAUNIT BS 275
            self.writer.write_bit_short(ds.dimaunit);
            // DIMFRAC BS 276
            self.writer.write_bit_short(ds.dimfrac);
            // DIMLUNIT BS 277
            self.writer.write_bit_short(ds.dimlunit);
            // DIMDSEP BS 278
            self.writer.write_bit_short(ds.dimdsep);
            // DIMTMOVE BS 279
            self.writer.write_bit_short(ds.dimtmove);
            // DIMJUST BS 280
            self.writer.write_bit_short(ds.dimjust);
            // DIMSD1 B 281
            self.writer.write_bit(ds.dimsd1);
            // DIMSD2 B 282
            self.writer.write_bit(ds.dimsd2);
            // DIMTOLJ BS 283
            self.writer.write_bit_short(ds.dimtolj);
            // DIMTZIN BS 284
            self.writer.write_bit_short(ds.dimtzin);
            // DIMALTZ BS 285
            self.writer.write_bit_short(ds.dimaltz);
            // DIMALTTZ BS 286
            self.writer.write_bit_short(ds.dimalttz);
            // DIMUPT B 288
            self.writer.write_bit(ds.dimupt);
            // DIMATFIT BS 289
            self.writer.write_bit_short(ds.dimatfit);
        }

        // R2007+
        if self.version.r2007_plus() {
            // DIMFXLON B 290
            self.writer.write_bit(ds.dimfxlon);
        }

        // R2010+
        if self.version.r2010_plus() {
            // DIMTXTDIRECTION B 295
            self.writer.write_bit(ds.dimtxtdirection);
            // DIMALTMZF BD
            self.writer.write_bit_double(ds.dimaltmzf);
            // DIMALTMZS T
            self.writer.write_variable_text(&ds.dimaltmzs);
            // DIMMZF BD
            self.writer.write_bit_double(ds.dimmzf);
            // DIMMZS T
            self.writer.write_variable_text(&ds.dimmzs);
        }

        // R2000+
        if self.version.r2000_plus() {
            // DIMLWD BS 371
            self.writer.write_bit_short(ds.dimlwd);
            // DIMLWE BS 372
            self.writer.write_bit_short(ds.dimlwe);
        }

        // Common: Unknown B 70
        self.writer.write_bit(false);

        // ── Handle references ───────────────────────────────────────

        // External reference block handle (hard pointer)
        self.writer
            .write_handle(DwgReferenceType::HardPointer, ds.xref_handle.value());

        // 340 DIMTXSTY (hard pointer)
        self.writer
            .write_handle(DwgReferenceType::HardPointer, ds.dimtxsty_handle.value());

        // R2000+
        if self.version.r2000_plus() {
            // 341 DIMLDRBLK (hard pointer)
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ds.dimldrblk.value());
            // 342 DIMBLK (hard pointer)
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ds.dimblk.value());
            // 343 DIMBLK1 (hard pointer)
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ds.dimblk1.value());
            // 344 DIMBLK2 (hard pointer)
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ds.dimblk2.value());
        }

        // R2007+
        if self.version.r2007_plus() {
            // 345 dimltype (hard pointer)
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ds.dimltex_handle.value());
            // 346 dimltex1 (hard pointer)
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ds.dimltex1_handle.value());
            // 347 dimltex2 (hard pointer)
            self.writer
                .write_handle(DwgReferenceType::HardPointer, ds.dimltex2_handle.value());
        }

        self.register_object(ds.handle);
    }

    // ── Block entity writing ────────────────────────────────────────

    /// Write block begin/entities/end for every block record.
    fn write_block_entities(&mut self) {
        use crate::io::dwg::parallel::{map_chunks, worker_count};

        let block_records: Vec<BlockRecord> = self
            .document
            .block_records
            .iter()
            .map(|br| br.clone())
            .collect();

        for br in &block_records {
            // An xref block record references an external drawing: its contents
            // live in that file, not here. Some hosts merge the resolved xref
            // geometry into the block record for display; serializing those as
            // owned entities would bind/explode the xref into the host file on
            // the next open. Write the header with an empty owned list and skip
            // the entity loop entirely, leaving only the BLOCK/ENDBLK markers.
            // This matches the reader, which writes/reads no owned-object count
            // for an xref block (see the `is_xref` guards in the header).
            let is_xref = br.flags.is_xref || br.flags.is_xref_overlay;

            // The block header's owned-handle list MUST match the objects the
            // entity loop below actually writes (br.entity_handles + their
            // sub-entities). Compute that set first.
            //
            // A live editing session can leave DANGLING handles in the block's
            // chain: deleting an entity removes it from the document but its
            // handle may stay listed here until the chain is next rebuilt. A
            // header that promises more owned objects than the entity loop
            // writes makes AutoCAD stop reading the block at the first
            // dangling handle — the file opens EMPTY (issue: model space with
            // 40 claimed / 16 real entities). Keep only handles that resolve
            // to a live entity; the entity loop below uses the same list so
            // header and stream always agree.
            // A block may own records the semantic model does not hold (an xref
            // block with merged geometry kept only as preserved raw bytes).
            // They are still written, so the header must keep listing them or
            // the block silently loses its contents.
            let live_handles: Vec<Handle> = br
                .entity_handles
                .iter()
                .copied()
                .filter(|h| {
                    self.document.entity_index.contains_key(h)
                        || (self.document.raw_object_records.contains_key(h)
                            && self.plan.is_replay(*h))
                })
                .collect();
            // An xref block with no local geometry still uses the empty list;
            // when the source DWG actually contains entities in the block
            // (merged xref geometry), they must be written or they are lost.
            let has_local_geometry = !live_handles.is_empty();
            let entity_handles_for_header = if is_xref && !has_local_geometry {
                Vec::new()
            } else {
                // Phase 18 defect (ACadSharp "Item Vertex2D already has an
                // owner"): the R2004+ BLOCK_RECORD owned list must contain only
                // the block's TOP-LEVEL entities. POLYLINE VERTEX/SEQEND and
                // INSERT ATTRIB handles are owned by their parent entity and
                // are NOT listed by AutoCAD: a real AC1018 drawing's
                // *Model_Space owned list holds 11,028 entries (TEXT/INSERT/
                // POINT/POLYLINE), while this writer listed 44,744 including
                // 20,672 VERTEX_2D + 6,532 ATTRIB + 3,686 VERTEX_3D + 2,823
                // SEQEND. A strict reader then assigns those children two
                // owners and rejects the file. Pre-R2004 keeps the historical
                // expansion because no evidence for those layouts exists yet.
                let expanded = if self.version.r2004_plus() {
                    live_handles.clone()
                } else {
                    self.expand_entity_handles(&live_handles)
                };
                // Prefer the original DWG-binary order/handles when available,
                // but only when they describe exactly the same set — otherwise
                // the file had entities added or removed since it was read and
                // the stored list is stale, leaving the header pointing at
                // handles that are never written. AutoCAD stops reading a
                // block's contents at the first such dangling owned handle,
                // silently dropping every entity after it. Drop stale entries
                // and fall back to the live set.
                match self.document.block_entity_handles.get(&br.handle) {
                    Some(orig) => {
                        use std::collections::HashSet;
                        let valid: HashSet<u64> = expanded.iter().map(|h| h.value()).collect();
                        let filtered: Vec<Handle> =
                            orig.iter().copied().filter(|h| valid.contains(&h.value())).collect();
                        if filtered.len() == expanded.len() {
                            filtered
                        } else {
                            expanded
                        }
                    }
                    None => expanded,
                }
            };
            self.write_block_header_with_handles(br, &entity_handles_for_header, !is_xref || has_local_geometry);
            self.write_block_begin(br);

            if !is_xref || has_local_geometry {
                // Look up entities by handle from the document. Iterate the
                // dangling-filtered list so the pre-R2004 prev/next links
                // never point at a handle that is not in the stream.
                let handles = &live_handles;
                let len = handles.len();
                let parallel = self.version.r2004_plus() && handles.len() >= 1_024;
                let mut i = 0usize;
                while i < len {
                    if parallel
                        && self
                            .document
                            .entity_index
                            .get(&handles[i])
                            .is_some_and(|idx| {
                                Self::parallel_entity_safe(self.document.entities[*idx].as_ref())
                            })
                    {
                        let start = i;
                        i += 1;
                        while i < len
                            && self
                                .document
                                .entity_index
                                .get(&handles[i])
                                .is_some_and(|idx| {
                                    Self::parallel_entity_safe(
                                        self.document.entities[*idx].as_ref(),
                                    )
                                })
                        {
                            i += 1;
                        }
                        let run = &handles[start..i];
                        let mut unique = ahash::AHashSet::new();
                        let safe_to_batch = run.len() >= 1_024
                            && run.iter().all(|handle| {
                                !self.registered_handles.contains(&handle.value())
                                    && unique.insert(handle.value())
                            });
                        if safe_to_batch {
                            let worker_count = worker_count();
                            let chunk_size =
                                ((run.len() + worker_count * 4 - 1) / (worker_count * 4))
                                    .max(512);
                            let batches: Vec<ParallelEntityBatch> =
                                map_chunks(run, chunk_size, |chunk| {
                                    self.serialize_parallel_entity_batch(chunk)
                                });
                            for batch in batches {
                                self.append_parallel_entity_batch(batch);
                            }
                            continue;
                        }
                        for (offset, eh) in run.iter().enumerate() {
                            if let Some(&idx) = self.document.entity_index.get(eh) {
                                self.prev_handle = (start + offset > 0)
                                    .then(|| handles[start + offset - 1]);
                                self.next_handle = (start + offset + 1 < len)
                                    .then(|| handles[start + offset + 1]);
                                self.write_entity(&self.document.entities[idx]);
                            }
                        }
                        continue;
                    }

                    let eh = &handles[i];
                    if let Some(&idx) = self.document.entity_index.get(eh) {
                        let entity = &self.document.entities[idx];
                        // Set prev/next for entity linking (pre-R2004)
                        self.prev_handle = if i > 0 {
                            Some(handles[i - 1])
                        } else {
                            None
                        };
                        self.next_handle = if i + 1 < len {
                            Some(handles[i + 1])
                        } else {
                            None
                        };

                        self.write_entity(entity);
                    }
                    i += 1;
                }
            }

            self.prev_handle = None;
            self.next_handle = None;

            self.write_block_end(br);
        }
    }

    fn parallel_entity_safe(entity: &EntityType) -> bool {
        !matches!(
            entity,
            EntityType::Insert(_)
                | EntityType::Polyline2D(_)
                | EntityType::Polyline3D(_)
                | EntityType::PolyfaceMesh(_)
                | EntityType::PolygonMesh(_)
                | EntityType::Polyline(_)
                | EntityType::Solid3D(_)
                | EntityType::Region(_)
                | EntityType::Body(_)
                | EntityType::Surface(_)
                | EntityType::Block(_)
                | EntityType::BlockEnd(_)
        )
    }

    fn serialize_parallel_entity_batch(&self, handles: &[Handle]) -> ParallelEntityBatch {
        let encoding = self.encoding_ctx.target_encoding;
        let mut worker = Self {
            version: self.version,
            dxf_version: self.dxf_version,
            document: self.document,
            writer: DwgMergedWriter::with_encoding(
                self.version,
                self.dxf_version,
                encoding,
            ),
            output: Vec::with_capacity(handles.len().saturating_mul(64)),
            handle_map: Vec::with_capacity(handles.len()),
            object_queue: VecDeque::new(),
            prev_handle: None,
            next_handle: None,
            next_alloc_handle: self.next_alloc_handle,
            model_space_extents: None,
            sab_entries: Vec::new(),
            pending_has_ds_data: false,
            visited_objects: HashSet::new(),
            registered_handles: HashSet::with_capacity(handles.len()),
            owner_overrides: std::collections::HashMap::new(),
            linetype_handles: std::collections::HashMap::new(),
            fidelity_errors: Vec::new(),
            encoding_ctx: std::sync::Arc::clone(&self.encoding_ctx),
            plan: std::sync::Arc::clone(&self.plan),
            omitted_objects: Vec::new(),
            replayed_records: 0,
            rewritten_records: 0,
            pending_layer_handle: None,
        };
        for handle in handles {
            if let Some(&idx) = worker.document.entity_index.get(handle) {
                worker.write_entity(&worker.document.entities[idx]);
            }
        }
        ParallelEntityBatch {
            output: worker.output,
            handle_map: worker.handle_map,
            object_queue: worker.object_queue,
            registered_handles: worker.registered_handles,
            fidelity_errors: worker.fidelity_errors,
        }
    }

    fn append_parallel_entity_batch(&mut self, batch: ParallelEntityBatch) {
        debug_assert!(
            batch
                .registered_handles
                .iter()
                .all(|handle| !self.registered_handles.contains(handle)),
            "parallel entity batch emitted a duplicate handle"
        );
        let base = self.output.len() as u32;
        self.output.extend_from_slice(&batch.output);
        self.handle_map.extend(
            batch
                .handle_map
                .into_iter()
                .map(|(handle, offset)| (handle, base + offset)),
        );
        self.object_queue.extend(batch.object_queue);
        self.registered_handles.extend(batch.registered_handles);
        self.fidelity_errors.extend(batch.fidelity_errors);
    }

    /// Expand entity_handles to include sub-entity handles (vertices, faces,
    /// SEQENDs, ATTRIBs) that are children of compound entities.
    fn expand_entity_handles(&self, handles: &[Handle]) -> Vec<Handle> {
        let mut expanded = Vec::new();
        for &eh in handles {
            expanded.push(eh);
            if let Some(&idx) = self.document.entity_index.get(&eh) {
                let entity = self.document.entities[idx].as_ref();
                match entity {
                    EntityType::PolyfaceMesh(e) => {
                        for v in &e.vertices {
                            if !v.common.handle.is_null() { expanded.push(v.common.handle); }
                        }
                        for f in &e.faces {
                            if !f.common.handle.is_null() { expanded.push(f.common.handle); }
                        }
                        if let Some(sh) = e.seqend_handle {
                            if !sh.is_null() { expanded.push(sh); }
                        }
                    }
                    EntityType::Polyline2D(e) => {
                        for v in &e.vertices {
                            if !v.handle.is_null() { expanded.push(v.handle); }
                        }
                        if let Some(sh) = e.seqend_handle {
                            if !sh.is_null() { expanded.push(sh); }
                        }
                    }
                    EntityType::Polyline3D(e) => {
                        for v in &e.vertices {
                            if !v.handle.is_null() { expanded.push(v.handle); }
                        }
                    }
                    EntityType::PolygonMesh(e) => {
                        for v in &e.vertices {
                            if !v.common.handle.is_null() { expanded.push(v.common.handle); }
                        }
                    }
                    EntityType::Insert(e) if e.has_attributes() => {
                        for att in &e.attributes {
                            if !att.common.handle.is_null() { expanded.push(att.common.handle); }
                        }
                        if let Some(sh) = e.seqend_handle {
                            if !sh.is_null() { expanded.push(sh); }
                        }
                    }
                    _ => {}
                }
            }
        }
        expanded
    }

    /// Write a BLOCK_HEADER (block record) object with explicit entity handles.
    fn write_block_header_with_handles(
        &mut self,
        record: &BlockRecord,
        entity_handles: &[Handle],
        write_owned_count: bool,
    ) {
        // Phase 10: replay the header verbatim when its block is untouched.
        // Membership changes always mark the record dirty through the planner's
        // structural (container → member) edges, so a replay here can only
        // happen for a block whose member list is unchanged.
        let _ = write_owned_count;
        if self.try_replay_raw(record.handle) {
            return;
        }

        self.write_common_non_entity_data(
            common::OBJ_BLOCK_HEADER,
            record.handle,
            self.document.block_records.handle(),
            &[],
            &None,
        );

        // Entry name (DWG uses bare names without numeric suffixes)
        let dwg_name = dwg_block_name(&record.name);
        self.write_name("BLOCK_RECORD", record.handle, dwg_name);
        // Xref dependant
        self.write_xref_dependant_bit();

        // Anonymous flag
        self.writer.write_bit(record.flags.anonymous);
        // Has attributes
        self.writer.write_bit(record.flags.has_attributes);
        // Is xref
        self.writer.write_bit(record.flags.is_xref);
        // Is xref overlay
        self.writer.write_bit(record.flags.is_xref_overlay);

        // R2000+: loaded bit
        if self.version.r2000_plus() {
            self.writer.write_bit(false); // is loaded
        }

        // R2004+: owned object count (non-xref)
        if self.version.r2004_plus() && write_owned_count {
            self.writer.write_bit_long(entity_handles.len() as i32);
        }

        // Base point. The block *record* carries the authoritative value read
        // from the source header; the BLOCK marker is only a fallback for
        // programmatically created blocks, where the record may still be zero.
        // (Preferring the marker's copy silently reset every block whose header
        // had to be rewritten to the origin.)
        let mut base_pt = record.base_point;
        if base_pt == crate::types::Vector3::ZERO {
            if let Some(point) = record.entity_handles.iter().find_map(|eh| {
                match self.document.entity_index.get(eh).map(|&idx| self.document.entities[idx].as_ref()) {
                    Some(EntityType::Block(b)) => Some(b.base_point),
                    _ => None,
                }
            }) {
                base_pt = point;
            }
        }
        self.writer.write_3bit_double(base_pt);

        // Xref path
        self.write_name("BLOCK_XREF_PATH", record.handle, &record.xref_path);

        // R2000+: insert count bytes + block description + preview data
        if self.version.r2000_plus() {
            // Insert count bytes (non-zero bytes followed by zero terminator)
            for &b in &record.insert_count_bytes {
                self.writer.write_byte(b);
            }
            self.writer.write_byte(0);

            // Block description
            self.writer.write_variable_text(&record.description);

            // Preview data
            self.writer.write_bit_long(record.preview_data.len() as i32);
            for &b in &record.preview_data {
                self.writer.write_byte(b);
            }
        }

        // R2007+: units, explodable, scaling
        if self.version.r2007_plus() {
            self.writer.write_bit_short(record.units);
            self.writer.write_bit(record.explodable);
            self.writer
                .write_byte(if record.scale_uniformly { 1 } else { 0 });
        }

        // NULL handle (hard pointer)
        self.writer
            .write_handle(DwgReferenceType::HardPointer, 0);

        // BLOCK entity handle (hard owner)
        self.writer.write_handle(
            DwgReferenceType::HardOwnership,
            record.block_entity_handle.value(),
        );

        // R13-R2000: first/last entity handles
        if self.version.r13_15_only() && !record.flags.is_xref && !record.flags.is_xref_overlay {
            let first = entity_handles.first().copied().unwrap_or(Handle::NULL);
            let last = entity_handles.last().copied().unwrap_or(Handle::NULL);
            self.writer
                .write_handle(DwgReferenceType::SoftPointer, first.value());
            self.writer
                .write_handle(DwgReferenceType::SoftPointer, last.value());
        }

        // R2004+: entity handles (hard owner). Xref blocks own no entities in
        // the format — the owned-object count is skipped above, so the reader
        // reads zero handles here. Writing any would desync the handle stream
        // and corrupt the block record on read, matching the R13-R2000 guard.
        if self.version.r2004_plus() && write_owned_count {
            for h in entity_handles {
                self.writer
                    .write_handle(DwgReferenceType::HardOwnership, h.value());
            }
        }

        // ENDBLK handle (hard owner)
        self.writer.write_handle(
            DwgReferenceType::HardOwnership,
            record.block_end_handle.value(),
        );

        // R2000+: insert handles come BEFORE the layout handle (ODA spec
        // order: endblk, inserts[num_inserts], layout). Writing layout first
        // desyncs the handle stream for any block that is referenced by an
        // insert, making AutoCAD discard the block record (eWrongObjectType).
        if self.version.r2000_plus() {
            for &ih in &record.insert_handles {
                self.writer
                    .write_handle(DwgReferenceType::SoftPointer, ih.value());
            }
        }

        // R2000+: layout handle
        if self.version.r2000_plus() {
            self.writer
                .write_handle(DwgReferenceType::HardPointer, record.layout.value());
        }

        self.register_object(record.handle);
    }

    /// Write BLOCK entity (block begin).
    fn write_block_begin(&mut self, record: &BlockRecord) {
        // Phase 10: BLOCK/ENDBLK markers are ordinary records; replay them
        // verbatim unless the planner had to touch this block.
        if self.try_replay_raw(record.block_entity_handle) {
            return;
        }
        let block = if !record.block_entity_handle.is_null() {
            // BLOCK/ENDBLK markers are *records*, not block members: the
            // document model deliberately excludes them from `entity_index`
            // (`CadDocument::entities()` filters Block/BlockEnd), and
            // BLOCK_RECORD owns their handles. Looking them up in
            // entity_index was therefore always a false positive (Phase 17
            // review: doctor printed "BLOCK handle ... NOT in entity_index"
            // for the default *Model_Space / *Paper_Space records and then
            // reported zero warnings).
            //
            // A marker is usable when the semantic Block entity exists;
            // otherwise it is re-synthesised from the BLOCK_RECORD (the
            // normal path for default blocks and for blocks whose marker was
            // never decoded). Raw replay is handled above.
            let result = self
                .document
                .entity_index
                .get(&record.block_entity_handle)
                .and_then(|&idx| {
                    if let EntityType::Block(b) = self.document.entities[idx].as_ref() {
                        Some(b.clone())
                    } else {
                        None
                    }
                });
            if result.is_none()
                && !record.block_entity_handle.is_null()
                && !self
                    .document
                    .raw_object_records
                    .contains_key(&record.block_entity_handle)
                && std::env::var_os("CIVILCAD_DEBUG_BLOCKS").is_some()
            {
                // Genuinely unresolvable marker: keep it visible in debug
                // builds but never as unstructured stdout noise in doctor.
                eprintln!(
                    "[blocks] synthesising BLOCK marker {:#X} for '{}' (no semantic entity, no raw record)",
                    record.block_entity_handle.value(),
                    record.name
                );
            }
            result
        } else {
            None
        };
        let (handle, name, use_raw_name) = if let Some(ref b) = block {
            (b.common.handle, b.name.as_str(), true)
        } else {
            (record.block_entity_handle, record.name.as_str(), false)
        };

        let mut common = block
            .as_ref()
            .map(|b| &b.common)
            .cloned()
            .unwrap_or_else(|| EntityCommon {
                handle,
                owner_handle: record.handle,
                ..Default::default()
            });
        // The block record is the structural owner even when a damaged or
        // loosely decoded BLOCK marker carried a different common owner.
        common.owner_handle = record.handle;

        self.write_common_entity_data(
            common::OBJ_BLOCK,
            common.handle,
            common.owner_handle,
            &common.layer,
            &common.color,
            &common.line_weight,
            &common.transparency,
            common.invisible,
            common.linetype_scale,
            &common.linetype,
            &common.linetype_handle,
            &common.extended_data,
            &common.reactors,
            &common.xdictionary_handle,
            common.graphic_data.as_deref(),
            common.entity_mode, common.material_flags, &common.material_handle, common.shadow_flags, common.plotstyle_flags, &common.plotstyle_handle,
            &common.color_book_handle, &common.full_visual_style_handle,
            &common.face_visual_style_handle, &common.edge_visual_style_handle,
        );

        // Phase 18 defect B: write the marker name verbatim. A real AC1018
        // file's BLOCK markers are named *Model_Space, *Paper_Space,
        // *Paper_Space0, *U107, *D130 ... i.e. the layout suffix IS part of
        // the marker identity. dwg_block_name() collapsed "*Paper_Space0" to
        // "*Paper_Space", so a drawing with more than one layout shipped two
        // markers with the same name (ACadSharp: "An item with the same key
        // *Paper_Space has already been added", 47 corpus files).
        let _ = use_raw_name;
        self.write_name("BLOCK_MARKER", common.handle, block_marker_name(name));

        self.register_object(common.handle);
    }

    /// Write ENDBLK entity (block end).
    fn write_block_end(&mut self, record: &BlockRecord) {
        if self.try_replay_raw(record.block_end_handle) {
            return;
        }
        let block_end = if !record.block_end_handle.is_null() {
            self.document.entity_index.get(&record.block_end_handle)
                .and_then(|&idx| {
                    if let EntityType::BlockEnd(be) = self.document.entities[idx].as_ref() {
                        Some(be.clone())
                    } else {
                        None
                    }
                })
        } else {
            None
        };

        let mut common = block_end
            .map(|be| be.common)
            .unwrap_or_else(|| EntityCommon {
                handle: record.block_end_handle,
                owner_handle: record.handle,
                ..Default::default()
            });
        common.owner_handle = record.handle;

        self.write_common_entity_data(
            common::OBJ_ENDBLK,
            common.handle,
            common.owner_handle,
            &common.layer,
            &common.color,
            &common.line_weight,
            &common.transparency,
            common.invisible,
            common.linetype_scale,
            &common.linetype,
            &common.linetype_handle,
            &common.extended_data,
            &common.reactors,
            &common.xdictionary_handle,
            common.graphic_data.as_deref(),
            common.entity_mode, common.material_flags, &common.material_handle, common.shadow_flags, common.plotstyle_flags, &common.plotstyle_handle,
            &common.color_book_handle, &common.full_visual_style_handle,
            &common.face_visual_style_handle, &common.edge_visual_style_handle,
        );

        self.register_object(common.handle);
    }

    // ── Object queue draining ───────────────────────────────────────

    /// Drain the object queue, writing each non-graphical object.
    fn write_objects(&mut self) {
        // Phase 1: drain the queue (root dict entries + xdict handles)
        while let Some(handle) = self.object_queue.pop_front() {
            if self.visited_objects.contains(&handle) {
                continue;
            }
            if let Some(obj) = self.document.objects.get(&handle) {
                self.visited_objects.insert(handle);
                let obj = obj.clone();
                self.write_object(&obj);
            }
        }

        // Phase 2: write any remaining objects not yet visited.
        // Extension dictionaries on table entries (layers, block records,
        // etc.) may not be reachable from the root dictionary chain because
        // the table entry structs don't store xdictionary handles.  This
        // loop catches all orphaned dictionaries, XRecords, etc.
        //
        // First, seed visited_objects with ALL handles already written
        // (table controls, table entries, block entities, Phase 1 objects)
        // to prevent Phase 2 from creating duplicate handle→offset entries
        // that would corrupt the Object Map.
        for &(handle_val, _) in &self.handle_map {
            self.visited_objects.insert(Handle::from(handle_val));
        }

        // Determinism: the object table is a HashMap, so its iteration order is
        // randomised per process. Writing "remaining" objects in that order made
        // the same edit produce different bytes on every run. Always emit in
        // ascending handle order so a save is reproducible.
        let mut remaining: Vec<(Handle, crate::objects::ObjectType)> = self
            .document
            .objects
            .iter()
            .filter(|(h, _)| !self.visited_objects.contains(h))
            .map(|(h, o)| (*h, o.clone()))
            .collect();
        remaining.sort_by_key(|(handle, _)| handle.value());

        for (handle, obj) in remaining {
            self.visited_objects.insert(handle);
            self.write_object(&obj);
            // Drain any newly enqueued objects (children of orphan dicts)
            while let Some(child) = self.object_queue.pop_front() {
                if self.visited_objects.contains(&child) {
                    continue;
                }
                if let Some(child_obj) = self.document.objects.get(&child) {
                    self.visited_objects.insert(child);
                    let child_obj = child_obj.clone();
                    self.write_object(&child_obj);
                }
            }
        }
    }

    // ── Access helpers ──────────────────────────────────────────────

    /// Get the output bytes.
    pub fn output(&self) -> &[u8] {
        &self.output
    }

    /// Get the handle map.
    pub fn handle_map(&self) -> &[(u64, u32)] {
        &self.handle_map
    }
}

// ── Tests ──────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_writer_creates_for_default_document() {
        let doc = CadDocument::new();
        let writer = DwgObjectWriter::new(&doc);
        assert!(writer.is_ok());
    }

    #[test]
    fn object_writer_writes_basic_document() {
        let doc = CadDocument::new();
        let writer = DwgObjectWriter::new(&doc).unwrap();
        let (output, handle_map, _, _, _, _) = writer.write();
        // Should have produced some output (at least the 0x0DCA marker)
        assert!(!output.is_empty());
        // Should have recorded some handles (table controls + entries)
        assert!(!handle_map.is_empty());
    }

    #[test]
    fn object_writer_encodes_dca_marker() {
        let doc = CadDocument::new();
        let writer = DwgObjectWriter::new(&doc).unwrap();
        let (output, _, _, _, _, _) = writer.write();
        // First 4 bytes should be 0x0DCA as little-endian i32
        if output.len() >= 4 {
            let marker = i32::from_le_bytes([output[0], output[1], output[2], output[3]]);
            assert_eq!(marker, 0x0DCA);
        }
    }
}

#[cfg(test)]
mod p15_font_tests {
    use super::sanitize_legacy_font_name;

    #[test]
    fn ascii_font_names_pass_through() {
        let enc = encoding_rs::BIG5;
        assert_eq!(sanitize_legacy_font_name("txt.shx", enc), "txt.shx");
        assert_eq!(sanitize_legacy_font_name("sino161.shx", enc), "sino161.shx");
        assert_eq!(sanitize_legacy_font_name("", enc), "");
    }

    #[test]
    fn unencodable_font_name_is_rejected_not_substituted() {
        // Phase 17: no silent txt.shx / BigFont substitution. Unencodable
        // names are reported so the writer can block the output.
        let enc = encoding_rs::BIG5;
        assert!(super::validate_font_name("ï¿½Ø±d.shx", enc, super::FontKind::Shx).is_err());
        assert!(super::validate_font_name(r"\U+00EF.shx", enc, super::FontKind::BigFont).is_err());
    }

    #[test]
    fn legal_names_survive_including_paths_and_cjk() {
        let enc = encoding_rs::BIG5;
        assert_eq!(
            super::validate_font_name("華康.shx", enc, super::FontKind::Shx).unwrap(),
            "華康.shx"
        );
        assert_eq!(
            super::validate_font_name(r"C:\WESTV9\SUPPORT\STMEAS1.SHX", enc, super::FontKind::Shx).unwrap(),
            r"C:\WESTV9\SUPPORT\STMEAS1.SHX"
        );
        assert_eq!(
            super::validate_font_name("bigfont.shx", enc, super::FontKind::BigFont).unwrap(),
            "bigfont.shx"
        );
    }
}

#[cfg(test)]
mod phase18_name_tests {
    use super::{block_marker_name, dwg_block_name};

    #[test]
    fn block_marker_keeps_layout_suffix() {
        // ACadSharp keys block markers by name: collapsing the suffix produced
        // two markers called "*Paper_Space" in one file.
        assert_eq!(block_marker_name("*Paper_Space0"), "*Paper_Space0");
        assert_eq!(block_marker_name("*Paper_Space12"), "*Paper_Space12");
        assert_eq!(block_marker_name("*U107"), "*U107");
    }

    #[test]
    fn block_header_still_uses_the_bare_layout_name() {
        // A real drawing's BLOCK_HEADER records are named "*Paper_Space"
        // (verified with LibreDWG on /sdcard/AIWork/26106 files).
        assert_eq!(dwg_block_name("*Paper_Space0"), "*Paper_Space");
        assert_eq!(dwg_block_name("*Model_Space3"), "*Model_Space");
        assert_eq!(dwg_block_name("*D130"), "*D130");
    }
}
