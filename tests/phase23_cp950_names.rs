//! Phase 23 R04: pre-R2007 (AC1015/AC1018) code-page / NAME-field contracts.
//!
//! Reproduces the real AutoCAD 2006 symptom where CJK layer/layout names were
//! written as literal `\U+XXXX` bytes (or silently dropped) so RENAME and COM
//! `vla-item` could not find them, plus the AC1018 file-header and unit-variable
//! contracts.

use std::io::Cursor;

use acadrust::entities::{
    AttributeEntity, Block, BlockEnd, EntityType, Insert, Text as TextEntity,
};
use acadrust::objects::ObjectType;
use acadrust::tables::BlockRecord;
use acadrust::types::{DxfVersion, Vector3};
use acadrust::{CadDocument, DwgReader, DwgWriter};

/// File-header offset 0x0B: maintenance release byte.
const HEADER_MAINTENANCE: usize = 0x0B;
/// File-header offset 0x11: "version of the app which stored the file".
const HEADER_RELEASE: usize = 0x11;
/// File-header offset 0x13: compact DWG code-page id (u16 LE).
const HEADER_CODEPAGE: usize = 0x13;

fn header_codepage(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[HEADER_CODEPAGE], bytes[HEADER_CODEPAGE + 1]])
}

fn has_literal_escape(bytes: &[u8]) -> bool {
    bytes.windows(3).any(|w| w == b"\\U+")
}

fn reopen(bytes: &[u8]) -> CadDocument {
    let mut reader = DwgReader::from_stream(Cursor::new(bytes));
    reader.read().expect("reopen written DWG")
}

fn layout_names(document: &CadDocument) -> Vec<String> {
    let mut names: Vec<String> = document
        .objects
        .values()
        .filter_map(|object| match object {
            ObjectType::Layout(layout) => Some(layout.name.clone()),
            _ => None,
        })
        .collect();
    names.sort();
    names
}

fn layout_dict_keys(document: &CadDocument) -> Vec<String> {
    let mut keys: Vec<String> = document
        .objects
        .values()
        .filter_map(|object| match object {
            ObjectType::Dictionary(dict) => Some(dict.entries.iter().map(|(k, _)| k.clone())),
            _ => None,
        })
        .flatten()
        .collect();
    keys.sort();
    keys
}

fn layer_names(document: &CadDocument) -> Vec<String> {
    let mut names: Vec<String> = document.layers.iter().map(|l| l.name.clone()).collect();
    names.sort();
    names
}


/// Create a block definition (`TITLE`) and a model-space INSERT that owns two
/// Chinese ATTRIBs. A standalone ATTRIB has no owner record in DWG (attributes
/// are children of an INSERT/SEQEND chain), so the fixture must use an INSERT.
fn add_attributed_insert(document: &mut CadDocument, tag: &str, value: &str, second: (&str, &str)) {
    let mut record = BlockRecord::new("TITLE");
    record.handle = document.allocate_handle();
    record.block_entity_handle = document.allocate_handle();
    record.block_end_handle = document.allocate_handle();
    let record_handle = record.handle;
    let block_entity_handle = record.block_entity_handle;
    let block_end_handle = record.block_end_handle;
    document.block_records.add(record).expect("add block record");

    let mut block = Block::new("TITLE".to_string(), Vector3::ZERO);
    block.common.handle = block_entity_handle;
    block.common.owner_handle = record_handle;
    document
        .add_entity(EntityType::Block(block))
        .expect("add BLOCK");
    let mut endblock = BlockEnd::new();
    endblock.common.handle = block_end_handle;
    endblock.common.owner_handle = record_handle;
    document
        .add_entity(EntityType::BlockEnd(endblock))
        .expect("add ENDBLK");

    let mut insert = Insert::new("TITLE".to_string(), Vector3::new(10.0, 10.0, 0.0));
    insert.common.layer = "文字說明".to_string();
    let mut first = AttributeEntity::new(tag.to_string(), value.to_string());
    first.common.layer = "文字說明".to_string();
    let mut other = AttributeEntity::new(second.0.to_string(), second.1.to_string());
    other.common.layer = "文字說明".to_string();
    insert.attributes.push(first);
    insert.attributes.push(other);
    document.add_entity(EntityType::Insert(insert)).expect("add INSERT");
}

fn new_document(version: DxfVersion, code_page: &str) -> CadDocument {
    let mut document = CadDocument::new();
    document.version = version;
    document.set_output_code_page(code_page);
    document.dwg_source_version = None;
    document
}

fn add_layer(document: &mut CadDocument, name: &str) {
    let handle = document.allocate_handle();
    let mut layer = acadrust::tables::Layer::new(name);
    layer.handle = handle;
    document.layers.add(layer).expect("add layer");
}

fn add_text(document: &mut CadDocument, value: &str) -> u64 {
    let mut text = TextEntity::new();
    text.value = value.to_string();
    text.insertion_point = acadrust::types::Vector3::new(1.0, 2.0, 0.0);
    document
        .add_entity(EntityType::Text(text))
        .expect("add TEXT")
        .value()
}

// ── 1. Code page escalation must see CJK that exists only in a layout name ──

#[test]
fn cjk_only_in_layout_name_escalates_code_page_and_never_writes_escapes() {
    let mut document = new_document(DxfVersion::AC1018, "ANSI_1252");
    add_layer(&mut document, "ASCII_ONLY");
    // Every other user-visible string is ASCII; the only CJK is the layout
    // name (object name + ACAD_LAYOUT dictionary key). Before the fix the scan
    // missed it, the code page stayed ANSI_1252, and the layout name was
    // written as literal `\U+914D\U+7F6E\U+0031` bytes.
    document
        .add_layout("配置1")
        .expect("add CJK layout");

    let (name, index) = acadrust::io::dxf::code_page::effective_code_page(&document);
    assert_eq!(name, "BIG5");
    assert_eq!(index, 41);

    let bytes = DwgWriter::write_to_vec(&document).expect("write AC1018");
    assert_eq!(header_codepage(&bytes), 41, "file header must carry ANSI_950 id 41");
    assert_eq!(bytes[HEADER_RELEASE], 0x19, "AC1018 release byte");
    assert!(
        !has_literal_escape(&bytes),
        "no literal \\U+ escape may be written into an AC1018 file"
    );

    let reopened = reopen(&bytes);
    assert!(layout_names(&reopened).contains(&"配置1".to_string()));
    assert!(
        layout_dict_keys(&reopened).contains(&"配置1".to_string()),
        "ACAD_LAYOUT dictionary key lost: {:?}",
        layout_dict_keys(&reopened)
    );
}

// ── 2. Traditional Chinese names/layout/ATTRIB text round-trip on AC1018 ───

#[test]
fn traditional_chinese_names_layout_and_attrib_round_trip() {
    let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
    for name in ["中心線", "文字說明", "地面高", "設計高程", "道路縱斷面"] {
        add_layer(&mut document, name);
    }
    document.add_layout("配置1").expect("add layout");
    add_text(&mut document, "文字說明 中心線");
    add_attributed_insert(&mut document, "地面高", "設計高程", ("文字說明", "道路縱斷面"));

    let bytes = DwgWriter::write_to_vec(&document).expect("write AC1018");
    assert_eq!(header_codepage(&bytes), 41);
    assert_eq!(bytes[HEADER_RELEASE], 0x19);
    assert_eq!(
        bytes[HEADER_MAINTENANCE], 0x4C,
        "fresh AC1018 files use the AutoCAD 2006 maintenance byte"
    );
    assert!(!has_literal_escape(&bytes));

    let reopened = reopen(&bytes);
    let names = layer_names(&reopened);
    for expected in ["中心線", "文字說明", "地面高", "設計高程", "道路縱斷面"] {
        assert!(
            names.contains(&expected.to_string()),
            "layer {expected:?} lost, got {names:?}"
        );
    }
    assert!(layout_names(&reopened).contains(&"配置1".to_string()));
    assert!(layout_dict_keys(&reopened).contains(&"配置1".to_string()));

    let text_values: Vec<&str> = reopened
        .entities()
        .filter_map(|entity| match entity {
            EntityType::Text(t) => Some(t.value.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text_values.contains(&"文字說明 中心線"),
        "TEXT lost: {text_values:?}"
    );
    let attribs: Vec<(String, String)> = reopened
        .entities()
        .filter_map(|entity| match entity {
            EntityType::Insert(insert) => Some(
                insert
                    .attributes
                    .iter()
                    .map(|a| (a.tag.clone(), a.value.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        attribs.contains(&("地面高".to_string(), "設計高程".to_string())),
        "ATTRIB lost: {attribs:?}"
    );
    assert!(
        attribs.contains(&("文字說明".to_string(), "道路縱斷面".to_string())),
        "ATTRIB lost: {attribs:?}"
    );
}

// ── 3. A NAME that the code page cannot carry must fail closed ────────────

#[test]
fn unencodable_layout_name_fails_closed_instead_of_dropping_characters() {
    let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
    // Simplified Chinese characters are not in classic Big5/CP950; the WHATWG
    // encoder only has HKSCS pairs that AutoCAD 2006 cannot decode (the real
    // bad file lost `设计高程` completely). Must be a hard error, not silence.
    add_layer(&mut document, "设计高程");
    let error = DwgWriter::write_to_vec(&document)
        .expect_err("a name with classic-CP950-unrepresentable characters must not be written");
    let message = error.to_string();
    assert!(message.contains("LAYER"), "error must name the field: {message}");
    assert!(
        message.contains("U+8BBE"),
        "error must name the character: {message}"
    );
}

#[test]
fn name_with_whatwg_only_byte_pair_fails_closed_but_entity_text_keeps_escape() {
    // F-0016 split: entity TEXT keeps AutoCAD's `\U+XXXX` semantics for
    // characters where WHATWG Big5 and classic CP950 disagree …
    let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
    add_text(&mut document, "Ф"); // U+0424, classic CP950 vs WHATWG differ
    let bytes = DwgWriter::write_to_vec(&document).expect("entity text write");
    assert!(
        has_literal_escape(&bytes),
        "entity TEXT keeps the `\\U+XXXX` escape (AutoCAD semantics)"
    );
    let reopened = reopen(&bytes);
    let values: Vec<&str> = reopened
        .entities()
        .filter_map(|entity| match entity {
            EntityType::Text(t) => Some(t.value.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(values, vec!["Ф"]);

    // … but a NAME with the same character cannot be a literal escape.
    let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
    add_layer(&mut document, "Ф");
    let error = DwgWriter::write_to_vec(&document)
        .expect_err("NAME fields must never carry \\U+ escapes");
    let message = error.to_string();
    assert!(message.contains("LAYER"), "{message}");
    assert!(message.contains("U+0424"), "{message}");
}

// ── 4. CJK dictionary keys (layout names) survive both DWG generations ─────

#[test]
fn cjk_layout_dictionary_key_round_trips_ac1018_and_ac1032() {
    for version in [DxfVersion::AC1018, DxfVersion::AC1032] {
        let mut document = new_document(version, "ANSI_950");
        document.add_layout("配置1").expect("add layout");
        let bytes = DwgWriter::write_to_vec(&document).expect("write");
        assert!(!has_literal_escape(&bytes));
        let reopened = reopen(&bytes);
        let keys = layout_dict_keys(&reopened);
        assert!(
            keys.contains(&"配置1".to_string()),
            "{version:?}: ACAD_LAYOUT key lost, keys={keys:?}"
        );
        assert!(layout_names(&reopened).contains(&"配置1".to_string()));
    }
}

// ── 5. Code-page override API keeps the numeric id in sync ────────────────

#[test]
fn set_output_code_page_switches_name_and_written_bytes_together() {
    use acadrust::io::dxf::code_page::{effective_code_page, EncodingContext};

    // `effective_code_page` only rewrites the name when a 1252 document is
    // promoted to BIG5; an explicit override keeps its own name.
    let cases: [(&str, &str, u16); 3] = [
        ("ANSI_936", "ANSI_936", 39),
        ("ANSI_950", "ANSI_950", 41),
        ("ANSI_1252", "ANSI_1252", 30),
    ];
    for (override_name, expected_name, expected_id) in cases {
        let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
        add_layer(&mut document, "Ground");
        document.set_output_code_page(override_name);

        let (name, index) = effective_code_page(&document);
        assert_eq!(name, expected_name, "effective name for {override_name}");
        assert_eq!(index, expected_id, "effective id for {override_name}");
        let context = EncodingContext::new(&document);
        assert_eq!(context.codepage_id, expected_id);
        assert_eq!(context.target_encoding.name(), {
            // encoding_rs names: GBK / Big5 / windows-1252
            match override_name {
                "ANSI_936" => "GBK",
                "ANSI_950" => "Big5",
                _ => "windows-1252",
            }
        });

        let bytes = DwgWriter::write_to_vec(&document).expect("write");
        assert_eq!(
            header_codepage(&bytes),
            expected_id,
            "file header 0x13 for {override_name}"
        );
        assert_eq!(layer_names(&reopen(&bytes)), vec!["0", "Ground"]);
    }
}

#[test]
fn set_output_code_page_encodes_chinese_in_the_selected_code_page() {
    // ANSI_936 (GBK) must actually write GBK bytes, not the stale source BIG5
    // id: the real CLI bug wrote header id 41 while encoding GBK, and the
    // reader then decoded GBK bytes as Big5 (mojibake names).
    let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
    add_layer(&mut document, "文字");
    document.set_output_code_page("ANSI_936");

    let bytes = DwgWriter::write_to_vec(&document).expect("write");
    assert_eq!(header_codepage(&bytes), 39);
    assert!(acadrust::io::dxf::code_page::document_has_cjk(&document));
    let reopened = reopen(&bytes);
    assert!(reopened.layers.iter().any(|l| l.name == "文字"));
}

// ── 6. AC1018 header contract: maintenance preservation/normalisation ─────

#[test]
fn ac1018_maintenance_is_preserved_only_when_legal() {
    // Same-format save with a legal preserved value keeps it.
    let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
    document.maintenance_version = 0x44;
    document.dwg_source_version = Some(DxfVersion::AC1018);
    let bytes = DwgWriter::write_to_vec(&document).expect("write");
    assert_eq!(bytes[HEADER_MAINTENANCE], 0x44, "legal source value preserved");

    // Cross-version save (AC1032 doc converted to AC1018) must not leak 0x04.
    let mut document = new_document(DxfVersion::AC1018, "ANSI_950");
    document.maintenance_version = 0x04;
    document.dwg_source_version = Some(DxfVersion::AC1032);
    let bytes = DwgWriter::write_to_vec(&document).expect("write");
    assert_eq!(
        bytes[HEADER_MAINTENANCE], 0x4C,
        "AC1018 must use its own maintenance byte, not AC1032's"
    );
    assert_eq!(bytes[HEADER_RELEASE], 0x19);
}

// ── 7. Unit header variables must survive read→write→read ────────────────

#[test]
fn unit_header_variables_round_trip_ac1015_ac1018_ac1021() {
    for version in [
        DxfVersion::AC1015,
        DxfVersion::AC1018,
        DxfVersion::AC1021,
    ] {
        let mut document = new_document(version, "ANSI_950");
        document.header.linear_unit_format = 2; // LUNITS engineering
        document.header.linear_unit_precision = 4; // LUPREC
        document.header.angular_unit_format = 0; // AUNITS decimal degrees
        document.header.angular_unit_precision = 8; // AUPREC
        document.header.insertion_units = 4; // INSUNITS millimetres
        document.header.measurement = 1; // MEASUREMENT metric
        add_layer(&mut document, "中心線");

        let bytes = DwgWriter::write_to_vec(&document).expect("write");
        let reopened = reopen(&bytes);
        assert_eq!(reopened.header.linear_unit_format, 2, "{version:?} LUNITS");
        assert_eq!(
            reopened.header.linear_unit_precision, 4,
            "{version:?} LUPREC"
        );
        assert_eq!(reopened.header.angular_unit_format, 0, "{version:?} AUNITS");
        assert_eq!(
            reopened.header.angular_unit_precision, 8,
            "{version:?} AUPREC"
        );
        assert_eq!(reopened.header.insertion_units, 4, "{version:?} INSUNITS");
        assert_eq!(reopened.header.measurement, 1, "{version:?} MEASUREMENT");

        // A second write must be a fixed point for the unit variables.
        let bytes = DwgWriter::write_to_vec(&reopened).expect("rewrite");
        let again = reopen(&bytes);
        assert_eq!(again.header.linear_unit_format, 2);
        assert_eq!(again.header.linear_unit_precision, 4);
        assert_eq!(again.header.angular_unit_format, 0);
        assert_eq!(again.header.angular_unit_precision, 8);
        assert_eq!(again.header.insertion_units, 4);
        assert_eq!(again.header.measurement, 1);
    }
}
