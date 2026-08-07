//! Minimal SCIP reader for rust-analyzer's compiler-resolved symbol sidecar.
//!
//! SCIP is protobuf, but pgmcp needs only five stable fields. Keeping this
//! narrow wire reader avoids adding a generated-code dependency and makes an
//! unknown field safely skippable as the upstream schema evolves.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::AsyncReadExt;

async fn drain_limited<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut retained = Vec::with_capacity(limit.min(64 * 1024));
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| format!("read compiler diagnostic stream: {error}"))?;
        if read == 0 {
            return Ok(retained);
        }
        let remaining = limit.saturating_sub(retained.len());
        retained.extend_from_slice(&buffer[..read.min(remaining)]);
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScipIndex {
    pub documents: Vec<ScipDocument>,
    pub tool_name: String,
    pub tool_version: String,
}

#[derive(Debug, Clone, Default)]
pub struct ScipDocument {
    pub relative_path: String,
    pub occurrences: Vec<ScipOccurrence>,
    pub symbols: Vec<ScipSymbol>,
}

#[derive(Debug, Clone, Default)]
pub struct ScipOccurrence {
    pub range: Vec<u32>,
    pub symbol: String,
    pub roles: u32,
    pub enclosing_range: Vec<u32>,
}

impl ScipOccurrence {
    pub fn is_definition(&self) -> bool {
        self.roles & 1 == 1
    }

    pub fn start(&self) -> Option<(u32, u32)> {
        (self.range.len() >= 3).then(|| (self.range[0], self.range[1]))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScipSymbol {
    pub symbol: String,
    pub kind: u32,
    pub display_name: String,
    pub enclosing_symbol: String,
}

pub fn decode(bytes: &[u8]) -> Result<ScipIndex, String> {
    let mut cursor = Cursor::new(bytes);
    let mut index = ScipIndex::default();
    while let Some((field, wire)) = cursor.key()? {
        match (field, wire) {
            (1, 2) => {
                let (name, version) = decode_metadata(cursor.bytes()?)?;
                index.tool_name = name;
                index.tool_version = version;
            }
            (2, 2) => index.documents.push(decode_document(cursor.bytes()?)?),
            _ => cursor.skip(wire)?,
        }
    }
    Ok(index)
}

fn decode_metadata(bytes: &[u8]) -> Result<(String, String), String> {
    let mut cursor = Cursor::new(bytes);
    while let Some((field, wire)) = cursor.key()? {
        if field == 2 && wire == 2 {
            return decode_tool_info(cursor.bytes()?);
        }
        cursor.skip(wire)?;
    }
    Ok((String::new(), String::new()))
}

fn decode_tool_info(bytes: &[u8]) -> Result<(String, String), String> {
    let mut cursor = Cursor::new(bytes);
    let mut name = String::new();
    let mut version = String::new();
    while let Some((field, wire)) = cursor.key()? {
        match (field, wire) {
            (1, 2) => name = cursor.string()?,
            (2, 2) => version = cursor.string()?,
            _ => cursor.skip(wire)?,
        }
    }
    Ok((name, version))
}

fn decode_document(bytes: &[u8]) -> Result<ScipDocument, String> {
    let mut cursor = Cursor::new(bytes);
    let mut doc = ScipDocument::default();
    while let Some((field, wire)) = cursor.key()? {
        match (field, wire) {
            (1, 2) => doc.relative_path = cursor.string()?,
            (2, 2) => doc.occurrences.push(decode_occurrence(cursor.bytes()?)?),
            (3, 2) => doc.symbols.push(decode_symbol(cursor.bytes()?)?),
            _ => cursor.skip(wire)?,
        }
    }
    Ok(doc)
}

fn decode_occurrence(bytes: &[u8]) -> Result<ScipOccurrence, String> {
    let mut cursor = Cursor::new(bytes);
    let mut occurrence = ScipOccurrence::default();
    while let Some((field, wire)) = cursor.key()? {
        match (field, wire) {
            (1, 2) => occurrence.range = cursor.packed_u32()?,
            (2, 2) => occurrence.symbol = cursor.string()?,
            (3, 0) => occurrence.roles = cursor.varint()? as u32,
            (7, 2) => occurrence.enclosing_range = cursor.packed_u32()?,
            _ => cursor.skip(wire)?,
        }
    }
    Ok(occurrence)
}

fn decode_symbol(bytes: &[u8]) -> Result<ScipSymbol, String> {
    let mut cursor = Cursor::new(bytes);
    let mut symbol = ScipSymbol::default();
    while let Some((field, wire)) = cursor.key()? {
        match (field, wire) {
            (1, 2) => symbol.symbol = cursor.string()?,
            (5, 0) => symbol.kind = cursor.varint()? as u32,
            (6, 2) => symbol.display_name = cursor.string()?,
            (8, 2) => symbol.enclosing_symbol = cursor.string()?,
            _ => cursor.skip(wire)?,
        }
    }
    Ok(symbol)
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn key(&mut self) -> Result<Option<(u32, u8)>, String> {
        if self.pos == self.bytes.len() {
            return Ok(None);
        }
        let key = self.varint()?;
        Ok(Some(((key >> 3) as u32, (key & 7) as u8)))
    }

    fn varint(&mut self) -> Result<u64, String> {
        let mut out = 0_u64;
        for shift in (0..70).step_by(7) {
            let byte = *self
                .bytes
                .get(self.pos)
                .ok_or_else(|| "truncated protobuf varint".to_string())?;
            self.pos += 1;
            out |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(out);
            }
        }
        Err("protobuf varint exceeds 64 bits".to_string())
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let len = self.varint()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| "truncated protobuf length-delimited field".to_string())?;
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn string(&mut self) -> Result<String, String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|e| format!("invalid SCIP UTF-8: {e}"))
    }

    fn packed_u32(&mut self) -> Result<Vec<u32>, String> {
        let mut nested = Cursor::new(self.bytes()?);
        let mut out = Vec::new();
        while nested.pos < nested.bytes.len() {
            out.push(nested.varint()? as u32);
        }
        Ok(out)
    }

    fn skip(&mut self, wire: u8) -> Result<(), String> {
        match wire {
            0 => {
                self.varint()?;
            }
            1 => self.advance(8)?,
            2 => {
                self.bytes()?;
            }
            5 => self.advance(4)?,
            _ => return Err(format!("unsupported protobuf wire type {wire}")),
        }
        Ok(())
    }

    fn advance(&mut self, len: usize) -> Result<(), String> {
        self.pos = self
            .pos
            .checked_add(len)
            .filter(|pos| *pos <= self.bytes.len())
            .ok_or_else(|| "truncated protobuf fixed-width field".to_string())?;
        Ok(())
    }
}

pub async fn run_rust_analyzer(
    binary: &str,
    project_root: &Path,
    profile: &crate::config::RustAnalysisProfile,
    timeout: Duration,
    max_output_bytes: usize,
    cancel: &AtomicBool,
) -> Result<ScipIndex, String> {
    let temp = tempfile::Builder::new()
        .prefix("pgmcp-analysis-")
        .suffix(".scip")
        .tempfile()
        .map_err(|e| format!("create SCIP output: {e}"))?;
    let output_path = temp.path().to_path_buf();
    let config = tempfile::Builder::new()
        .prefix("pgmcp-analysis-")
        .suffix(".json")
        .tempfile()
        .map_err(|e| format!("create rust-analyzer config: {e}"))?;
    let config_json = rust_analyzer_config(profile);
    tokio::fs::write(config.path(), serde_json::to_vec(&config_json).unwrap())
        .await
        .map_err(|e| format!("write rust-analyzer config: {e}"))?;
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("scip")
        .arg(project_root)
        .arg("--output")
        .arg(&output_path)
        .arg("--config-path")
        .arg(config.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|e| format!("start {binary}: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("capture {binary} stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("capture {binary} stderr"))?;
    let diagnostic_limit = max_output_bytes.min(1024 * 1024) / 2;
    let execution = async {
        tokio::try_join!(
            async {
                child
                    .wait()
                    .await
                    .map_err(|error| format!("wait for {binary}: {error}"))
            },
            drain_limited(stdout, diagnostic_limit),
            drain_limited(stderr, diagnostic_limit),
        )
    };
    tokio::pin!(execution);
    let (status, _stdout, stderr) = tokio::time::timeout(timeout, async {
        loop {
            tokio::select! {
                output = &mut execution => {
                    return output;
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    if cancel.load(Ordering::Acquire) {
                        return Err(format!("{binary} scip cancelled"));
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| format!("{binary} scip timed out after {}s", timeout.as_secs()))??;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        return Err(format!("{binary} scip failed: {stderr}"));
    }
    let metadata = tokio::fs::metadata(&output_path)
        .await
        .map_err(|e| format!("inspect SCIP output: {e}"))?;
    if metadata.len() > max_output_bytes as u64 {
        return Err(format!(
            "SCIP output is {} bytes, above configured {} byte limit",
            metadata.len(),
            max_output_bytes
        ));
    }
    let mut file = tokio::fs::File::open(&output_path)
        .await
        .map_err(|e| format!("open SCIP output: {e}"))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("read SCIP output: {e}"))?;
    decode(&bytes)
}

fn rust_analyzer_config(profile: &crate::config::RustAnalysisProfile) -> serde_json::Value {
    let features = if profile.all_features {
        serde_json::Value::String("all".to_string())
    } else {
        serde_json::json!(profile.features)
    };
    serde_json::json!({
        "cargo": {
            "features": features,
            "noDefaultFeatures": profile.no_default_features,
            "target": profile.target,
            "cfgs": profile.cfgs,
            "extraArgs": ["--offline", "--locked"],
            "extraEnv": {}
        },
        "procMacro": { "enable": true }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            bytes.push(byte);
            if value == 0 {
                return bytes;
            }
        }
    }

    fn length_field(field: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = varint(u64::from(field << 3 | 2));
        bytes.extend(varint(payload.len() as u64));
        bytes.extend_from_slice(payload);
        bytes
    }

    fn scalar_field(field: u32, value: u64) -> Vec<u8> {
        let mut bytes = varint(u64::from(field << 3));
        bytes.extend(varint(value));
        bytes
    }

    #[test]
    fn decodes_unknown_fields_and_document() {
        // Index.document = Document{relative_path:"src/lib.rs"}; field 99 is
        // deliberately unknown and must be skipped.
        let mut bytes = vec![0x12, 0x0c, 0x0a, 0x0a];
        bytes.extend_from_slice(b"src/lib.rs");
        bytes.extend_from_slice(&[0x98, 0x06, 0x01]);
        let decoded = decode(&bytes).expect("decode");
        assert_eq!(decoded.documents[0].relative_path, "src/lib.rs");
    }

    #[test]
    fn decodes_occurrences_symbols_ranges_roles_and_enclosing_metadata() {
        let symbol_name = b"rust-analyzer cargo fixture Item#run().";
        let mut occurrence = length_field(1, &[4, 7, 4, 10]);
        occurrence.extend(length_field(2, symbol_name));
        occurrence.extend(scalar_field(3, 1));
        occurrence.extend(length_field(7, &[3, 0, 8, 1]));
        let mut symbol = length_field(1, symbol_name);
        symbol.extend(scalar_field(5, 12));
        symbol.extend(length_field(6, b"run"));
        symbol.extend(length_field(8, b"rust-analyzer cargo fixture Item#"));
        let mut document = length_field(1, b"src/lib.rs");
        document.extend(length_field(2, &occurrence));
        document.extend(length_field(3, &symbol));
        let bytes = length_field(2, &document);

        let decoded = decode(&bytes).expect("decode complete SCIP subset");
        let document = &decoded.documents[0];
        assert_eq!(document.relative_path, "src/lib.rs");
        assert_eq!(document.occurrences[0].range, vec![4, 7, 4, 10]);
        assert_eq!(document.occurrences[0].start(), Some((4, 7)));
        assert!(document.occurrences[0].is_definition());
        assert_eq!(document.occurrences[0].enclosing_range, vec![3, 0, 8, 1]);
        assert_eq!(document.symbols[0].display_name, "run");
        assert_eq!(document.symbols[0].kind, 12);
        assert!(document.symbols[0].enclosing_symbol.ends_with("Item#"));
    }

    #[test]
    fn decodes_indexer_name_and_version() {
        let mut tool = length_field(1, b"rust-analyzer");
        tool.extend(length_field(2, b"1.97.1"));
        let metadata = length_field(2, &tool);
        let bytes = length_field(1, &metadata);
        let decoded = decode(&bytes).expect("decode SCIP metadata");
        assert_eq!(decoded.tool_name, "rust-analyzer");
        assert_eq!(decoded.tool_version, "1.97.1");
    }

    #[test]
    fn rejects_truncated_and_unsupported_wire_data() {
        assert!(decode(&[0x12, 0x05, 0x0a]).is_err());
        assert!(decode(&[0x0b]).is_err());
    }
}
