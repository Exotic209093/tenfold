//! UE4 package (`.uasset`, `.umap`) header parsing.
//!
//! Only what the transforms need: where the header ends, the import/export tables and
//! where the trailing bulk data starts. Everything is bounds-checked; malformed input
//! returns an error. The layout targets the UE4 ~4.5 fork ARK uses (file version 404:
//! 32-bit export sizes, no name hashes); newer versions that would change the table
//! strides are rejected rather than misparsed.

use anyhow::{bail, ensure, Result};

pub const MAGIC: u32 = 0x9E2A_83C1;

/// First file version with 64-bit export `SerialSize`/`SerialOffset`.
const VER_64BIT_EXPORT_SIZES: i32 = 511;
// The gates below only decide which summary fields precede the export table and how
// wide an export entry is.
const VER_ADD_STRING_ASSET_REFS: i32 = 384;
const VER_SEARCHABLE_NAMES: i32 = 510;
const VER_GATHERABLE_TEXT: i32 = 459;
const VER_LOCALIZATION_ID: i32 = 516;
const VER_NOT_FOR_EDITOR_GAME: i32 = 365;
const VER_IS_ASSET: i32 = 465;
const VER_PRELOAD_DEPENDENCIES: i32 = 507;

const MAX_STRING: usize = 1 << 16;
const MAX_ENTRIES: usize = 1 << 22;
const IMPORT_SIZE: usize = 28;

/// Bounds-checked little-endian reader.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8], pos: usize) -> Self {
        Self { buf, pos }
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n);
        let Some(s) = end.and_then(|e| self.buf.get(self.pos..e)) else {
            bail!(
                "unreal: read of {n} bytes at {} past end {}",
                self.pos,
                self.buf.len()
            );
        };
        self.pos += n;
        Ok(s)
    }

    pub fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }

    pub fn i32(&mut self) -> Result<i32> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u32(&mut self) -> Result<u32> {
        self.i32().map(|v| v as u32)
    }

    pub fn i64(&mut self) -> Result<i64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(i64::from_le_bytes(a))
    }

    /// Unreal `FString`: i32 length (negative = UTF-16) including the terminating NUL.
    pub fn fstring(&mut self) -> Result<String> {
        let n = self.i32()?;
        if n == 0 {
            return Ok(String::new());
        }
        let count = n.unsigned_abs() as usize;
        ensure!(count <= MAX_STRING, "unreal: string length {count}");
        if n > 0 {
            let b = self.take(count)?;
            ensure!(b[count - 1] == 0, "unreal: string not NUL terminated");
            Ok(b[..count - 1].iter().map(|&c| char::from(c)).collect())
        } else {
            let b = self.take(count * 2)?;
            let units: Vec<u16> = b
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            Ok(String::from_utf16_lossy(&units[..count - 1]))
        }
    }
}

/// Fields of `FPackageFileSummary` that matter for splitting a file into regions.
#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub legacy_version: i32,
    pub ue3_version: i32,
    pub ue4_version: i32,
    pub licensee_version: i32,
    pub total_header_size: usize,
    pub package_flags: u32,
    pub name_count: usize,
    pub name_offset: usize,
    pub export_count: usize,
    pub export_offset: usize,
    pub import_count: usize,
    pub import_offset: usize,
    pub depends_offset: usize,
    pub asset_registry_offset: usize,
    /// File offset where trailing bulk data (`PayloadAtEndOfFile`) starts.
    pub bulk_data_start: usize,
}

#[derive(Clone, Debug)]
pub struct Import {
    pub class_name: String,
    pub object_name: String,
}

#[derive(Clone, Debug)]
pub struct Export {
    pub class_name: String,
    pub object_name: String,
    pub serial_offset: usize,
    pub serial_size: usize,
}

#[derive(Clone, Debug)]
pub struct Package {
    pub summary: Summary,
    pub names: Vec<String>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
}

fn to_usize(v: i64, what: &str) -> Result<usize> {
    ensure!(v >= 0, "unreal: negative {what} {v}");
    usize::try_from(v).map_err(|_| anyhow::anyhow!("unreal: {what} {v} too large"))
}

fn count(v: i32, what: &str) -> Result<usize> {
    let n = to_usize(i64::from(v), what)?;
    ensure!(n <= MAX_ENTRIES, "unreal: {what} {n} unreasonable");
    Ok(n)
}

/// Parse `FPackageFileSummary` from the start of a package file.
pub fn parse_summary(file: &[u8]) -> Result<Summary> {
    parse_summary_head(file, file.len())
}

/// Like [`parse_summary`], from the first bytes of a `file_len`-byte package. `file` must
/// reach the name table (the summary's end); otherwise this is an error.
pub fn parse_summary_head(file: &[u8], file_len: usize) -> Result<Summary> {
    let mut r = Reader::new(file, 0);
    ensure!(r.u32()? == MAGIC, "unreal: bad package magic");
    let mut s = Summary {
        legacy_version: r.i32()?,
        ..Summary::default()
    };
    ensure!(
        (-8..=-2).contains(&s.legacy_version),
        "unreal: legacy version {}",
        s.legacy_version
    );
    if s.legacy_version != -4 {
        s.ue3_version = r.i32()?;
    }
    s.ue4_version = r.i32()?;
    s.licensee_version = r.i32()?;
    let custom = count(r.i32()?, "custom version count")?;
    for _ in 0..custom {
        match s.legacy_version {
            -2 => r.skip(8)?,
            -3 => {
                r.skip(20)?;
                r.fstring()?; // friendly name
            }
            _ => r.skip(20)?,
        }
    }
    s.total_header_size = to_usize(i64::from(r.i32()?), "header size")?;
    ensure!(
        s.total_header_size <= file_len,
        "unreal: header larger than file"
    );
    r.fstring()?;
    s.package_flags = r.u32()?;
    s.name_count = count(r.i32()?, "name count")?;
    s.name_offset = to_usize(i64::from(r.i32()?), "name offset")?;
    let v = s.ue4_version;
    if v >= VER_LOCALIZATION_ID {
        r.fstring()?;
    }
    if v >= VER_GATHERABLE_TEXT {
        r.skip(8)?;
    }
    s.export_count = count(r.i32()?, "export count")?;
    s.export_offset = to_usize(i64::from(r.i32()?), "export offset")?;
    s.import_count = count(r.i32()?, "import count")?;
    s.import_offset = to_usize(i64::from(r.i32()?), "import offset")?;
    s.depends_offset = to_usize(i64::from(r.i32()?), "depends offset")?;
    if v >= VER_ADD_STRING_ASSET_REFS {
        r.skip(8)?;
    }
    if v >= VER_SEARCHABLE_NAMES {
        r.skip(4)?;
    }
    for (what, off) in [
        ("name", s.name_offset),
        ("import", s.import_offset),
        ("export", s.export_offset),
    ] {
        ensure!(
            off <= s.total_header_size,
            "unreal: {what} table outside header"
        );
    }
    // The summary ends where the name table starts. Its tail is
    // `asset_registry:i32, bulk_start:i64, world_tile:i32, chunk_ids:[i32]`; the middle
    // (generations, engine versions, compression) varies, so anchor from the end.
    let mut found = None;
    for chunks in 0..=8usize {
        let len = 4 + 8 + 4 + 4 + 4 * chunks;
        let Some(start) = s.name_offset.checked_sub(len) else {
            continue;
        };
        if start < r.pos() {
            continue;
        }
        let mut t = Reader::new(file, start);
        let (reg, bulk, _world, n) = (t.i32()?, t.i64()?, t.i32()?, t.i32()?);
        if usize::try_from(n).is_ok_and(|n| n == chunks) {
            found = Some((reg, bulk));
            break;
        }
    }
    let Some((reg, bulk)) = found else {
        bail!("unreal: summary tail not found");
    };
    s.asset_registry_offset = to_usize(i64::from(reg), "asset registry offset")?;
    s.bulk_data_start = to_usize(bulk, "bulk data start")?;
    ensure!(s.bulk_data_start <= file_len, "unreal: bulk start past end");
    Ok(s)
}

/// Capacity to reserve for `count` table entries of at least `min_bytes` each, read
/// from `buf` starting at `at`: never more than the bytes left could hold, so a hostile
/// count cannot make a large allocation.
fn capacity(count: usize, buf: &[u8], at: usize, min_bytes: usize) -> usize {
    count.min(buf.len().saturating_sub(at) / min_bytes)
}

impl Package {
    /// Parse the summary and the name, import and export tables.
    pub fn parse(file: &[u8]) -> Result<Package> {
        Self::parse_head(file, file.len())
    }

    /// Like [`Package::parse`], from the first bytes of a `file_len`-byte package. Every
    /// check against the file size uses `file_len` and every read stays in `file`, so
    /// when this succeeds it returns exactly what [`Package::parse`] returns for the
    /// whole file. A `file` that ends before the tables do is an error (in well-formed
    /// packages they end inside the header, `total_header_size` bytes).
    pub fn parse_head(file: &[u8], file_len: usize) -> Result<Package> {
        let summary = parse_summary_head(file, file_len)?;
        let names = parse_names(file, &summary)?;
        let name_at = |r: &mut Reader| -> Result<String> {
            let (i, n) = (r.i32()?, r.i32()?);
            let base = names.get(usize::try_from(i)?).map_or("?", String::as_str);
            Ok(if n > 0 {
                format!("{base}_{}", n - 1)
            } else {
                base.to_owned()
            })
        };
        let mut imports = Vec::with_capacity(capacity(
            summary.import_count,
            file,
            summary.import_offset,
            IMPORT_SIZE,
        ));
        let mut r = Reader::new(file, summary.import_offset);
        for _ in 0..summary.import_count {
            let _package = name_at(&mut r)?;
            let class_name = name_at(&mut r)?;
            r.skip(4)?;
            let object_name = name_at(&mut r)?;
            imports.push(Import {
                class_name,
                object_name,
            });
        }
        ensure!(
            summary.import_offset + summary.import_count * IMPORT_SIZE <= summary.export_offset,
            "unreal: import table overlaps exports"
        );
        let v = summary.ue4_version;
        let wide = v >= VER_64BIT_EXPORT_SIZES;
        let stride = 12
            + 8
            + 4
            + if wide { 16 } else { 8 }
            + 12
            + 16
            + 4
            + if v >= VER_NOT_FOR_EDITOR_GAME { 4 } else { 0 }
            + if v >= VER_IS_ASSET { 4 } else { 0 }
            + if v >= VER_PRELOAD_DEPENDENCIES { 20 } else { 0 };
        if summary.export_count > 0 && summary.depends_offset > summary.export_offset {
            ensure!(
                summary.depends_offset - summary.export_offset == stride * summary.export_count,
                "unreal: export stride mismatch for file version {v}"
            );
        }
        let mut exports = Vec::with_capacity(capacity(
            summary.export_count,
            file,
            summary.export_offset,
            stride,
        ));
        let mut r = Reader::new(file, summary.export_offset);
        for _ in 0..summary.export_count {
            let (class_index, _super, _outer) = (r.i32()?, r.i32()?, r.i32()?);
            let object_name = name_at(&mut r)?;
            r.skip(4)?; // object flags
            let (size, off) = if wide {
                (r.i64()?, r.i64()?)
            } else {
                (i64::from(r.i32()?), i64::from(r.i32()?))
            };
            r.skip(stride - 20 - 4 - if wide { 16 } else { 8 })?;
            let class_name = match class_index {
                0 => "Class".to_owned(),
                i if i < 0 => imports
                    .get(usize::try_from(-i64::from(i) - 1)?)
                    .map_or_else(|| "?".to_owned(), |im| im.object_name.clone()),
                i => format!("export#{i}"),
            };
            exports.push(Export {
                class_name,
                object_name,
                serial_offset: to_usize(off, "export offset")?,
                serial_size: to_usize(size, "export size")?,
            });
        }
        for e in &exports {
            ensure!(
                e.serial_offset
                    .checked_add(e.serial_size)
                    .is_some_and(|end| end <= file_len),
                "unreal: export outside file"
            );
        }
        Ok(Package {
            summary,
            names,
            imports,
            exports,
        })
    }
}

fn parse_names(file: &[u8], s: &Summary) -> Result<Vec<String>> {
    let mut r = Reader::new(file, s.name_offset);
    let mut names = Vec::with_capacity(capacity(s.name_count, file, s.name_offset, 4));
    for _ in 0..s.name_count {
        names.push(r.fstring()?);
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_garbage_without_panicking() {
        assert!(Package::parse(&[]).is_err());
        assert!(Package::parse(&[0u8; 64]).is_err());
        let mut b = MAGIC.to_le_bytes().to_vec();
        b.extend((0..200u8).map(|i| i.wrapping_mul(31)));
        assert!(Package::parse(&b).is_err());
    }

    #[test]
    fn fstring_variants() {
        let mut r = Reader::new(&[3, 0, 0, 0, b'h', b'i', 0], 0);
        assert_eq!(r.fstring().unwrap(), "hi");
        let mut r = Reader::new(&[0xFE, 0xFF, 0xFF, 0xFF, b'h', 0, 0, 0], 0);
        assert_eq!(r.fstring().unwrap(), "h");
        let mut r = Reader::new(&[0xFF, 0xFF, 0xFF, 0x7F], 0);
        assert!(r.fstring().is_err());
    }
}
