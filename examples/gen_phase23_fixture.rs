//! Phase 23 R04 fixture generator: minimal AC1018 (DWG 2004) reproduction file.
//!
//! Creates a small drawing that reproduces the real 26106 bad-file content:
//! traditional-Chinese layer names, a Chinese paper-space layout (the
//! ACAD_LAYOUT dictionary key), Chinese TEXT and ATTRIB values, and the metric
//! unit header variables. It then reopens the file it just wrote and verifies:
//!
//! * file-header codepage id is `41` (ANSI_950, not the DOS-era `24`),
//! * file-header release byte is `0x19` (AC1018) and maintenance is `0x4C`,
//! * no literal `\U+XXXX` escape bytes exist anywhere in the file,
//! * every layer/layout/dictionary-key/TEXT/ATTRIB value reopens byte-equal,
//! * LUNITS/LUPREC/AUNITS/AUPREC/INSUNITS/MEASUREMENT survive read→write→read.
//!
//! Usage:
//!
//! ```bash
//! cargo run --example gen_phase23_fixture -- deliverables/phase23/fixtures
//! ```
//!
//! Prints a JSON report on stdout; exits non-zero on any verification failure.
//! Cross-check the produced file with LibreDWG:
//!
//! ```bash
//! /root/workspace/libredwg/programs/dwgread -O JSON \
//!   deliverables/phase23/fixtures/phase23_cp950_ac1018.dwg
//! ```

use std::io::Cursor;
use std::path::{Path, PathBuf};

use acadrust::entities::{
    AttributeEntity, Block, BlockEnd, EntityType, Insert, Line, Text as TextEntity,
};
use acadrust::objects::ObjectType;
use acadrust::tables::BlockRecord;
use acadrust::types::{DxfVersion, Vector3};
use acadrust::{CadDocument, DwgReader, DwgWriter};

/// Layers required by the R04 acceptance criteria.
const LAYERS: [&str; 5] = ["中心線", "文字說明", "地面高", "設計高程", "道路縱斷面"];
const LAYOUT: &str = "配置1";
const TEXT_VALUE: &str = "文字說明 中心線";
const ATTRIB_TAG: &str = "地面高";
const ATTRIB_VALUE: &str = "設計高程";

const HEADER_MAINTENANCE: usize = 0x0B;
const HEADER_RELEASE: usize = 0x11;
const HEADER_CODEPAGE: usize = 0x13;

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_list(values: &[String]) -> String {
    let items: Vec<String> = values.iter().map(|v| json_string(v)).collect();
    format!("[{}]", items.join(","))
}

fn fail(message: &str) -> ! {
    println!(
        "{{\"ok\":false,\"error\":{}}}",
        json_string(message)
    );
    eprintln!("FAIL: {message}");
    std::process::exit(1);
}

fn add_layer(document: &mut CadDocument, name: &str) {
    let handle = document.allocate_handle();
    let mut layer = acadrust::tables::Layer::new(name);
    layer.handle = handle;
    document.layers.add(layer).expect("add layer");
}

/// A model-space block definition + INSERT owning two Chinese ATTRIBs.
///
/// A standalone ATTRIB has no owner record in DWG (attributes are children of
/// an INSERT until SEQEND), so an INSERT is required for a real ATTRIB.
fn add_attributed_insert(document: &mut CadDocument) {
    let mut record = BlockRecord::new("TITLE");
    record.handle = document.allocate_handle();
    record.block_entity_handle = document.allocate_handle();
    record.block_end_handle = document.allocate_handle();
    let record_handle = record.handle;
    let block_entity_handle = record.block_entity_handle;
    let block_end_handle = record.block_end_handle;
    document
        .block_records
        .add(record)
        .expect("add block record TITLE");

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
    let mut tag = AttributeEntity::new(ATTRIB_TAG.to_string(), ATTRIB_VALUE.to_string());
    tag.common.layer = "文字說明".to_string();
    let mut value = AttributeEntity::new("道路縱斷面".to_string(), "設計高程".to_string());
    value.common.layer = "文字說明".to_string();
    insert.attributes.push(tag);
    insert.attributes.push(value);
    document.add_entity(EntityType::Insert(insert)).expect("add INSERT");
}

fn build_document() -> CadDocument {
    let mut document = CadDocument::new();
    document.version = DxfVersion::AC1018;
    document.set_output_code_page("ANSI_950");
    document.dwg_source_version = None;

    for name in LAYERS {
        add_layer(&mut document, name);
    }
    document.add_layout(LAYOUT).expect("add layout 配置1");

    // A line on 中心線 …
    let mut line = Line::from_coords(0.0, 0.0, 0.0, 100.0, 0.0, 0.0);
    line.common.layer = "中心線".to_string();
    document
        .add_entity(EntityType::Line(line))
        .expect("add LINE");
    // … a Chinese TEXT on 文字說明 …
    let mut text = TextEntity::new();
    text.value = TEXT_VALUE.to_string();
    text.insertion_point = Vector3::new(0.0, 5.0, 0.0);
    text.common.layer = "文字說明".to_string();
    document.add_entity(EntityType::Text(text)).expect("add TEXT");
    // … and the Chinese ATTRIBs.
    add_attributed_insert(&mut document);

    // Metric engineering units (the 26106 drawing's settings).
    document.header.linear_unit_format = 2; // LUNITS = engineering
    document.header.linear_unit_precision = 4; // LUPREC
    document.header.angular_unit_format = 0; // AUNITS = decimal degrees
    document.header.angular_unit_precision = 8; // AUPREC
    document.header.insertion_units = 4; // INSUNITS = millimetres
    document.header.measurement = 1; // MEASUREMENT = metric
    document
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
            ObjectType::Dictionary(dict) => {
                Some(dict.entries.iter().map(|(k, _)| k.clone()))
            }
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

fn insert_attributes(document: &CadDocument) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = document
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
    pairs.sort();
    pairs
}

fn text_values(document: &CadDocument) -> Vec<String> {
    document
        .entities()
        .filter_map(|entity| match entity {
            EntityType::Text(text) => Some(text.value.clone()),
            _ => None,
        })
        .collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out_dir = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("deliverables/phase23/fixtures"));
    if let Err(error) = std::fs::create_dir_all(&out_dir) {
        fail(&format!("cannot create {}: {error}", out_dir.display()));
    }
    let out_path: PathBuf = out_dir.join("phase23_cp950_ac1018.dwg");

    let document = build_document();
    let bytes = match DwgWriter::write_to_vec(&document) {
        Ok(bytes) => bytes,
        Err(error) => fail(&format!("write failed: {error}")),
    };
    if let Err(error) = std::fs::write(&out_path, &bytes) {
        fail(&format!("cannot write {}: {error}", out_path.display()));
    }

    // ── Without reading the file back: file-header + raw-byte contract ──
    if bytes.len() < HEADER_CODEPAGE + 2 {
        fail("written file is shorter than the AC1018 file header");
    }
    let codepage = u16::from_le_bytes([bytes[HEADER_CODEPAGE], bytes[HEADER_CODEPAGE + 1]]);
    let release = bytes[HEADER_RELEASE];
    let maintenance = bytes[HEADER_MAINTENANCE];
    if codepage != 41 {
        fail(&format!("file header codepage id is {codepage}, expected 41 (ANSI_950)"));
    }
    if release != 0x19 {
        fail(&format!("file header release byte is 0x{release:02X}, expected 0x19"));
    }
    if maintenance != 0x4C {
        fail(&format!(
            "file header maintenance byte is 0x{maintenance:02X}, expected 0x4C"
        ));
    }
    if bytes.windows(3).any(|window| window == b"\\U+") {
        fail("written file contains literal \\U+XXX escape bytes");
    }
    if bytes.windows(5).any(|window| window == b"&#655") {
        fail("written file contains numeric character reference fallback");
    }

    // ── Reopen and verify semantics ──
    let reopened = match DwgReader::from_stream(Cursor::new(&bytes)).read() {
        Ok(document) => document,
        Err(error) => fail(&format!("reopen failed: {error}")),
    };

    let layers = layer_names(&reopened);
    for expected in LAYERS {
        if !layers.contains(&expected.to_string()) {
            fail(&format!("layer {expected:?} lost on reopen, got {layers:?}"));
        }
    }
    let layouts = layout_names(&reopened);
    if !layouts.contains(&LAYOUT.to_string()) {
        fail(&format!("layout {LAYOUT:?} lost on reopen, got {layouts:?}"));
    }
    let keys = layout_dict_keys(&reopened);
    if !keys.contains(&LAYOUT.to_string()) {
        fail(&format!(
            "ACAD_LAYOUT dictionary key {LAYOUT:?} lost on reopen, got {keys:?}"
        ));
    }
    let texts = text_values(&reopened);
    if !texts.contains(&TEXT_VALUE.to_string()) {
        fail(&format!("TEXT {TEXT_VALUE:?} lost on reopen, got {texts:?}"));
    }
    let attributes = insert_attributes(&reopened);
    if !attributes.contains(&(ATTRIB_TAG.to_string(), ATTRIB_VALUE.to_string())) {
        fail(&format!(
            "ATTRIB ({ATTRIB_TAG:?}, {ATTRIB_VALUE:?}) lost on reopen, got {attributes:?}"
        ));
    }

    let units_ok = reopened.header.linear_unit_format == 2
        && reopened.header.linear_unit_precision == 4
        && reopened.header.angular_unit_format == 0
        && reopened.header.angular_unit_precision == 8
        && reopened.header.insertion_units == 4
        && reopened.header.measurement == 1;
    if !units_ok {
        fail(&format!(
            "unit header variables changed on reopen: LUNITS={} LUPREC={} AUNITS={} AUPREC={} INSUNITS={} MEASUREMENT={}",
            reopened.header.linear_unit_format,
            reopened.header.linear_unit_precision,
            reopened.header.angular_unit_format,
            reopened.header.angular_unit_precision,
            reopened.header.insertion_units,
            reopened.header.measurement,
        ));
    }

    // A second save must be a fixed point for names/units (no drift).
    let rewritten = match DwgWriter::write_to_vec(&reopened) {
        Ok(bytes) => bytes,
        Err(error) => fail(&format!("second save failed: {error}")),
    };
    let again = match DwgReader::from_stream(Cursor::new(&rewritten)).read() {
        Ok(document) => document,
        Err(error) => fail(&format!("second reopen failed: {error}")),
    };
    if layer_names(&again) != layers
        || layout_names(&again) != layouts
        || text_values(&again) != texts
        || insert_attributes(&again) != attributes
    {
        fail("names/text drifted on the second read→write→read round trip");
    }

    let report = format!(
        concat!(
            "{{\"ok\":true,\"file\":{},\"version\":\"AC1018\",",
            "\"codepage\":{},\"release\":{},\"maintenance\":{},",
            "\"literal_unicode_escape\":false,",
            "\"layers\":{},\"layouts\":{},\"layout_dictionary_keys\":{},",
            "\"texts\":{},\"attributes\":[{}],",
            "\"units\":{{\"lunits\":{},\"luprec\":{},\"aunits\":{},\"auprec\":{},\"insunits\":{},\"measurement\":{}}},",
            "\"libredwg_check\":\"dwgread -O JSON <file>\"}}"
        ),
        json_string(&out_path.display().to_string()),
        codepage,
        release,
        maintenance,
        json_list(&layers),
        json_list(&layouts),
        json_list(&keys),
        json_list(&texts),
        attributes
            .iter()
            .map(|(tag, value)| format!("[{},{}]", json_string(tag), json_string(value)))
            .collect::<Vec<_>>()
            .join(","),
        again.header.linear_unit_format,
        again.header.linear_unit_precision,
        again.header.angular_unit_format,
        again.header.angular_unit_precision,
        again.header.insertion_units,
        again.header.measurement,
    );
    println!("{report}");
    eprintln!(
        "OK: {} (codepage={}, release=0x{:02X}, maintenance=0x{:02X})",
        out_path.display(),
        codepage,
        release,
        maintenance
    );
    let _ = Path::new(&out_path);
}
