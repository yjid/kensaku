//! Jupyter notebook (`.ipynb`) extraction.
//!
//! A notebook is JSON. Read markdown and code cell sources, plus plain-text
//! outputs (`stream` text and the `text/plain` MIME representation). Rich output
//! data such as embedded `image/*` payloads is skipped while parsing without
//! being retained in memory.

use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use super::delimited::clip_to_char_boundary;

/// Extracts searchable text from a Jupyter notebook, capped at `max_bytes`.
///
/// Files above the configured content file-size cap are skipped. A bounded
/// reader enforces the same limit while parsing, so a file that grows after the
/// metadata check cannot be read to EOF without bound.
pub fn extract_ipynb(path: &Path, max_bytes: usize) -> Option<String> {
    extract_ipynb_checked(path, max_bytes).0
}

/// Like [`extract_ipynb`], plus whether the failure was an I/O error that
/// should keep prior content and be retried rather than treated as empty.
pub fn extract_ipynb_checked(path: &Path, max_bytes: usize) -> (Option<String>, bool) {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return (None, true),
    };
    let max_file_bytes = super::content_max_file_size_bytes();
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(_) => return (None, true),
    };
    if meta.len() > max_file_bytes {
        return (None, false);
    }
    let max_source_bytes = usize::try_from(max_file_bytes).unwrap_or(usize::MAX);
    let mut reader = BoundedReader::new(BufReader::new(file), max_file_bytes.saturating_add(1));
    let mut deserializer = serde_json::Deserializer::from_reader(&mut reader);
    let extracted = match (NotebookSeed {
        max_bytes,
        max_source_bytes,
    })
    .deserialize(&mut deserializer)
    {
        Ok(extracted) => extracted,
        Err(error) => return (None, incomplete_json(&error)),
    };
    if let Err(error) = deserializer.end() {
        return (None, incomplete_json(&error));
    }
    if reader.bytes_read > max_file_bytes || !extracted.has_cells {
        return (None, false);
    }
    let text = extracted.out.trim_end_matches(['\r', '\n']);
    if text.trim().is_empty() {
        (None, false)
    } else {
        (Some(text.to_string()), false)
    }
}

/// I/O and incomplete-JSON failures are retryable; a structurally invalid
/// notebook is a definitive "no extractable text" answer.
fn incomplete_json(error: &serde_json::Error) -> bool {
    matches!(
        error.classify(),
        serde_json::error::Category::Io
            | serde_json::error::Category::Eof
            | serde_json::error::Category::Syntax
    )
}

/// A reader that stops at `limit` bytes so JSON parsing stays bounded even if
/// the file grows after its metadata was checked.
struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    bytes_read: u64,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
            bytes_read: 0,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let limit = usize::try_from(self.remaining)
            .unwrap_or(buf.len())
            .min(buf.len());
        let read = self.inner.read(&mut buf[..limit])?;
        self.remaining -= read as u64;
        self.bytes_read += read as u64;
        Ok(read)
    }
}

struct Extracted {
    out: String,
    max_bytes: usize,
    /// One raw cell source may need to exceed the text budget so Markdown
    /// cleanup can remove a large link destination before the budget applies.
    /// It stays bounded by the configured notebook file-size cap.
    max_source_bytes: usize,
    has_cells: bool,
}

impl Extracted {
    fn new(max_bytes: usize, max_source_bytes: usize) -> Self {
        Self {
            out: String::new(),
            max_bytes,
            max_source_bytes,
            has_cells: false,
        }
    }

    fn append_block(&mut self, text: &str) {
        append_text(&mut self.out, text, self.max_bytes);
    }
}

struct NotebookSeed {
    max_bytes: usize,
    max_source_bytes: usize,
}

impl<'de> DeserializeSeed<'de> for NotebookSeed {
    type Value = Extracted;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(NotebookVisitor {
            max_bytes: self.max_bytes,
            max_source_bytes: self.max_source_bytes,
        })
    }
}

struct NotebookVisitor {
    max_bytes: usize,
    max_source_bytes: usize,
}

impl<'de> Visitor<'de> for NotebookVisitor {
    type Value = Extracted;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a Jupyter notebook JSON object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut extracted = Extracted::new(self.max_bytes, self.max_source_bytes);
        while let Some(key) = map.next_key::<String>()? {
            if key == "cells" {
                map.next_value_seed(CellsSeed(&mut extracted))?;
            } else {
                let _: IgnoredAny = map.next_value()?;
            }
        }
        Ok(extracted)
    }
}

struct CellsSeed<'a>(&'a mut Extracted);

impl<'de> DeserializeSeed<'de> for CellsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_seq(CellsVisitor(self.0))
    }
}

struct CellsVisitor<'a>(&'a mut Extracted);

impl<'de> Visitor<'de> for CellsVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an array of notebook cells")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.0.has_cells = true;
        while seq.next_element_seed(CellSeed(&mut *self.0))?.is_some() {}
        Ok(())
    }
}

struct CellSeed<'a>(&'a mut Extracted);

impl<'de> DeserializeSeed<'de> for CellSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(CellVisitor(self.0))
    }
}

struct CellVisitor<'a>(&'a mut Extracted);

impl<'de> Visitor<'de> for CellVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a notebook cell object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut cell_type = String::new();
        let mut source = String::new();
        let mut source_truncated = false;
        let mut outputs = String::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "cell_type" => cell_type = map.next_value()?,
                "source" => {
                    // If the cell type has not been seen yet, keep the raw
                    // source up to the file cap so a later "markdown" value
                    // still gets cleaned before the text budget applies.
                    let source_limit = if cell_type.is_empty() || cell_type == "markdown" {
                        self.0.max_source_bytes
                    } else {
                        self.0.max_bytes
                    };
                    map.next_value_seed(TextSeed {
                        out: &mut source,
                        max_bytes: source_limit,
                        truncated: &mut source_truncated,
                    })?;
                }
                "outputs" => map.next_value_seed(OutputsSeed {
                    out: &mut outputs,
                    max_bytes: self.0.max_bytes,
                })?,
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        match cell_type.as_str() {
            "markdown" => {
                let source = super::markdown::strip(&source);
                self.0.append_block(&source);
            }
            "code" => {
                self.0.append_block(&source);
                self.0.append_block(&outputs);
            }
            _ => {}
        }
        Ok(())
    }
}

struct TextSeed<'a> {
    out: &'a mut String,
    max_bytes: usize,
    truncated: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for TextSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(TextVisitor {
            out: self.out,
            max_bytes: self.max_bytes,
            truncated: self.truncated,
        })
    }
}

struct TextVisitor<'a> {
    out: &'a mut String,
    max_bytes: usize,
    truncated: &'a mut bool,
}

impl<'de> Visitor<'de> for TextVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a string or an array of strings")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        append_raw(self.out, value, self.max_bytes, self.truncated);
        Ok(())
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        append_raw(self.out, &value, self.max_bytes, self.truncated);
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let out = self.out;
        let truncated = self.truncated;
        while seq
            .next_element_seed(TextSeed {
                out: &mut *out,
                max_bytes: self.max_bytes,
                truncated: &mut *truncated,
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct OutputsSeed<'a> {
    out: &'a mut String,
    max_bytes: usize,
}

impl<'de> DeserializeSeed<'de> for OutputsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(OutputsVisitor {
            out: self.out,
            max_bytes: self.max_bytes,
        })
    }
}

struct OutputsVisitor<'a> {
    out: &'a mut String,
    max_bytes: usize,
}

impl<'de> Visitor<'de> for OutputsVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an array of cell outputs")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let out = self.out;
        while seq
            .next_element_seed(OutputSeed {
                out: &mut *out,
                max_bytes: self.max_bytes,
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_string<E>(self, _: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct OutputSeed<'a> {
    out: &'a mut String,
    max_bytes: usize,
}

impl<'de> DeserializeSeed<'de> for OutputSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(OutputVisitor {
            out: self.out,
            max_bytes: self.max_bytes,
        })
    }
}

struct OutputVisitor<'a> {
    out: &'a mut String,
    max_bytes: usize,
}

impl<'de> Visitor<'de> for OutputVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a cell output object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut output_type = String::new();
        let mut text = String::new();
        let mut text_truncated = false;
        let mut plain = String::new();
        let mut plain_truncated = false;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "output_type" => output_type = map.next_value()?,
                "text" => map.next_value_seed(TextSeed {
                    out: &mut text,
                    max_bytes: self.max_bytes,
                    truncated: &mut text_truncated,
                })?,
                "data" => map.next_value_seed(TextDataSeed {
                    out: &mut plain,
                    max_bytes: self.max_bytes,
                    truncated: &mut plain_truncated,
                })?,
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        match output_type.as_str() {
            "stream" => append_text(self.out, &text, self.max_bytes),
            "execute_result" | "display_data" => append_text(self.out, &plain, self.max_bytes),
            _ => false,
        };
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_string<E>(self, _: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct TextDataSeed<'a> {
    out: &'a mut String,
    max_bytes: usize,
    truncated: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for TextDataSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(TextDataVisitor {
            out: self.out,
            max_bytes: self.max_bytes,
            truncated: self.truncated,
        })
    }
}

struct TextDataVisitor<'a> {
    out: &'a mut String,
    max_bytes: usize,
    truncated: &'a mut bool,
}

impl<'de> Visitor<'de> for TextDataVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a MIME data object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            if key == "text/plain" {
                map.next_value_seed(TextSeed {
                    out: self.out,
                    max_bytes: self.max_bytes,
                    truncated: self.truncated,
                })?;
            } else {
                let _: IgnoredAny = map.next_value()?;
            }
        }
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_string<E>(self, _: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

/// Appends one block, separating it from the previous one with a newline and
/// stopping at a character boundary before `max_bytes`.
fn append_text(out: &mut String, text: &str, max_bytes: usize) -> bool {
    let text = text.trim_end_matches(['\r', '\n']);
    if text.trim().is_empty() {
        return false;
    }
    if out.len() >= max_bytes {
        return true;
    }
    if !out.is_empty() {
        out.push('\n');
        if out.len() >= max_bytes {
            return true;
        }
    }
    let remaining = max_bytes.saturating_sub(out.len());
    let piece = clip_to_char_boundary(text, remaining);
    out.push_str(piece);
    piece.len() < text.len()
}

/// Appends text without adding separators, for multiline source arrays whose
/// entries already carry their line breaks.
fn append_raw(out: &mut String, text: &str, max_bytes: usize, truncated: &mut bool) {
    if text.is_empty() {
        return;
    }
    if *truncated || out.len() >= max_bytes {
        *truncated = true;
        return;
    }
    let remaining = max_bytes - out.len();
    let piece = clip_to_char_boundary(text, remaining);
    if piece.len() < text.len() {
        *truncated = true;
    }
    out.push_str(piece);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn new(extension: &str, bytes: &[u8]) -> Self {
            let path = Self::path_for(extension);
            std::fs::write(&path, bytes).expect("write temp file");
            Self { path }
        }

        fn path_for(extension: &str) -> PathBuf {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            std::env::temp_dir().join(format!(
                "kensaku-ipynb-{}-{}.{}",
                std::process::id(),
                id,
                extension
            ))
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    const SAMPLE: &[u8] = include_bytes!("../../../tests/fixtures/ipynb/sample.ipynb");

    #[test]
    fn sample_notebook_indexes_cells_and_plain_outputs_without_images() {
        let file = TempFile::new("ipynb", SAMPLE);
        assert_eq!(
            super::super::sniff_format(&file.path),
            super::super::DocumentFormat::Ipynb
        );
        let document = super::super::extract_document(&file.path, 1_000_000).expect("notebook");
        assert_eq!(document.format_name, "Jupyter Notebook");
        for wanted in [
            "Notebook title",
            "Markdown needle",
            "diagram alt",
            "code_needle",
            "code cell",
            "stream needle output",
            "plain display needle",
        ] {
            assert!(
                document.text.contains(wanted),
                "missing {wanted:?}: {}",
                document.text
            );
        }
        for unwanted in [
            "IMG_BASE64_MARKER",
            "iVBORw0KGgo",
            "hidden-link.example",
            "diagram.png",
            "raw-only needle",
        ] {
            assert!(
                !document.text.contains(unwanted),
                "should not index {unwanted:?}: {}",
                document.text
            );
        }
        let markdown = document.text.find("Markdown needle").expect("markdown");
        let code = document.text.find("code_needle").expect("code");
        assert!(markdown < code, "cells should keep notebook order");
    }

    #[test]
    fn string_sources_and_execute_result_plain_text_are_read() {
        let source = r#"{
            "cells": [{
                "cell_type": "code",
                "source": "alpha_source = 1",
                "outputs": [{
                    "output_type": "execute_result",
                    "data": {"text/plain": "beta_result"}
                }]
            }]
        }"#;
        let file = TempFile::new("ipynb", source.as_bytes());
        assert_eq!(
            extract_ipynb(&file.path, 10_000).as_deref(),
            Some("alpha_source = 1\nbeta_result")
        );
    }

    #[test]
    fn malformed_source_array_is_skipped_leniently() {
        let source = r#"{"cells": [{"cell_type": "code", "source": ["line1\n", 42, "line3"]}]}"#;
        let file = TempFile::new("ipynb", source.as_bytes());
        assert_eq!(
            extract_ipynb(&file.path, 10_000).as_deref(),
            Some("line1\nline3")
        );
    }

    #[test]
    fn notebook_snippet_uses_extracted_text_not_raw_json() {
        let file = TempFile::new("ipynb", SAMPLE);
        let _ = super::super::extract_document(&file.path, 1_000_000).expect("cached notebook");
        let snippet = crate::indexer::content::snippet_for_path(&file.path, "code_needle")
            .expect("notebook snippet");
        assert!(snippet.contains("code_needle"), "{snippet}");
        assert!(!snippet.contains("IMG_BASE64_MARKER"), "{snippet}");
    }

    #[test]
    fn source_array_stops_after_first_truncated_fragment() {
        let source = r#"{"cells": [{"cell_type": "code", "source": ["abc漢\n", "z"]}]}"#;
        let file = TempFile::new("ipynb", source.as_bytes());
        assert_eq!(extract_ipynb(&file.path, 4).as_deref(), Some("abc"));
    }

    #[test]
    fn markdown_budget_applies_after_link_cleanup() {
        let padding = "a".repeat(5_000);
        let source = format!(
            r#"{{"cells":[{{"cell_type":"markdown","source":["![Alt](data:image/png;base64,{padding}) Keep me"]}}]}}"#
        );
        let file = TempFile::new("ipynb", source.as_bytes());
        let text = extract_ipynb(&file.path, 50).expect("cleaned markdown");
        assert!(text.contains("Keep me"), "{text}");
        assert!(text.contains("Alt"), "{text}");
        assert!(!text.contains("data:image"), "{text}");
        assert!(!text.contains("aaaa"), "{text}");
        assert!(text.len() <= 50);
    }

    #[test]
    fn io_failures_are_marked_retryable() {
        let missing = Path::new("/nonexistent/kensaku.ipynb");
        assert_eq!(extract_ipynb_checked(missing, 1_000), (None, true));
        let dir = std::env::temp_dir();
        let (text, retry) = extract_ipynb_checked(&dir, 1_000);
        assert!(text.is_none());
        assert!(retry, "opening a directory as a notebook is an I/O failure");
    }

    #[test]
    fn incomplete_notebook_json_is_retryable() {
        let truncated = TempFile::new("ipynb", br#"{"cells": [{"cell_type": "code""#);
        assert_eq!(extract_ipynb_checked(&truncated.path, 1_000), (None, true));
        let wrong_shape = TempFile::new("ipynb", br#"{"cells": {}}"#);
        assert_eq!(
            extract_ipynb_checked(&wrong_shape.path, 1_000),
            (None, false)
        );
    }

    #[test]
    fn large_image_payload_is_skipped_without_retaining_it() {
        let image = "A".repeat(2_000_000);
        let source = format!(
            r#"{{"cells":[{{"cell_type":"code","source":["needle source"],"outputs":[{{"output_type":"display_data","data":{{"image/png":"{image}","text/plain":["visible result"]}}}}]}}]}}"#
        );
        let file = TempFile::new("ipynb", source.as_bytes());
        let started = Instant::now();
        let text = extract_ipynb(&file.path, 1_000).expect("notebook text");
        assert!(text.contains("needle source"), "{text}");
        assert!(text.contains("visible result"), "{text}");
        assert!(!text.contains("AAAA"), "{text}");
        assert!(text.len() <= 1_000);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn broken_json_and_missing_cells_return_none_without_panicking() {
        for bytes in [
            b"".as_slice(),
            b"{".as_slice(),
            br#"{"cells": ["#.as_slice(),
            br#"{"cells": {}}"#.as_slice(),
            br#"{"cells": [{"cell_type": "code", "source": 42}]}"#.as_slice(),
            &[0xff, 0x00, 0xfe, 0x01],
        ] {
            let file = TempFile::new("ipynb", bytes);
            let started = Instant::now();
            assert_eq!(extract_ipynb(&file.path, 10_000), None);
            assert!(started.elapsed() < Duration::from_secs(2));
        }
        assert_eq!(
            extract_ipynb(Path::new("/nonexistent/kensaku.ipynb"), 10_000),
            None
        );
    }

    #[test]
    fn output_is_capped_without_splitting_a_character() {
        let source = r#"{
            "cells": [
                {"cell_type": "markdown", "source": ["漢字 needle repeated needle repeated"]}
            ]
        }"#;
        let file = TempFile::new("ipynb", source.as_bytes());
        let text = extract_ipynb(&file.path, 10).expect("capped text");
        assert!(text.len() <= 10);
        assert!(text.starts_with("漢字"));
    }

    #[test]
    fn oversized_notebook_is_skipped_without_parsing() {
        let path = TempFile::path_for("ipynb");
        let too_big = super::super::content_max_file_size_bytes() + 1;
        let file = File::create(&path).expect("create large notebook");
        file.set_len(too_big).expect("set notebook length");
        drop(file);
        let _cleanup = TempFile { path: path.clone() };
        let started = Instant::now();
        assert!(extract_ipynb(&path, 1_000_000).is_none());
        assert!(super::super::extract_document(&path, 1_000_000).is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
