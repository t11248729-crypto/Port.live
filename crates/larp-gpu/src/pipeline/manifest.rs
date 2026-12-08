//! Crowd-sourced, zero-bytecode pipeline metadata manifests (`VICPMNF1`).
//!
//! A manifest captures only what a player's machine discovered about which
//! pipelines exist and which ones are actually used in gameplay:
//! - `drawn`: graphics pipeline keys drawn in play, ranked by vote count when
//!   multiple players' exports are merged
//! - `dispatched`: compute pipeline keys dispatched in play
//! - `quads`: graphics pipeline keys whose render-target set required a
//!   quad-mask variant
//! - `records`: `VICPSOS1` creation recipes (shader stage IDs, 64-bit hashes,
//!   and D3D12 graphics state subobjects) — **never** shader containers or
//!   game bytecode (`created-shaders.bin` is never opened).
//!
//! Bundling or loading a manifest lets a fresh install or a post-driver-update
//! run immediately prioritize and precompile the active gameplay PSOs behind
//! the startup screen (`PORT_PIPELINE_HOLD=drawn`) instead of waiting through
//! tens of thousands of unused permutations or stuttering in play.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use super::created;

const MAGIC: &[u8; 8] = b"VICPMNF1";
const HEADER_LEN: usize = 8 + 4 + 8 + 16;
const FORMAT_VERSION: u32 = 1;
const FLAG_ZLIB: u32 = 1;
const MAX_RAW_BYTES: usize = 256 * 1024 * 1024;

pub const DEFAULT_FILE_NAME: &str = "pso-manifest.bin";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PsoManifest {
    pub drawn: Vec<(String, u32)>,
    pub dispatched: Vec<String>,
    pub quads: Vec<String>,
    pub records: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManifestStats {
    pub drawn: usize,
    pub dispatched: usize,
    pub quads: usize,
    pub records: usize,
    pub file_bytes: u64,
}

impl PsoManifest {
    pub fn stats(&self, file_bytes: u64) -> ManifestStats {
        ManifestStats {
            drawn: self.drawn.len(),
            dispatched: self.dispatched.len(),
            quads: self.quads.len(),
            records: self.records.len(),
            file_bytes,
        }
    }

    /// Encodes this manifest into the versioned `VICPMNF1` binary container.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&FORMAT_VERSION.to_le_bytes());

        write_u32(&mut raw, self.drawn.len())?;
        for (key, votes) in &self.drawn {
            write_str(&mut raw, key)?;
            raw.extend_from_slice(&votes.to_le_bytes());
        }

        write_str_list(&mut raw, &self.dispatched)?;
        write_str_list(&mut raw, &self.quads)?;

        write_u32(&mut raw, self.records.len())?;
        for (key, body) in &self.records {
            if created::listed(body).is_none() {
                bail!("refusing to encode invalid VICPSOS1 record for key {key}");
            }
            write_str(&mut raw, key)?;
            write_u32(&mut raw, body.len())?;
            raw.extend_from_slice(body);
        }

        if raw.len() > MAX_RAW_BYTES {
            bail!("manifest payload exceeds {MAX_RAW_BYTES} bytes");
        }

        let digest = blake3::hash(&raw);
        let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
        let (z, rc) = zlib_rs::compress_slice(&mut compressed, &raw, zlib_rs::DeflateConfig::new(6));
        let (flags, payload): (u32, &[u8]) = if rc == zlib_rs::ReturnCode::Ok && z.len() < raw.len() {
            (FLAG_ZLIB, z)
        } else {
            (0, &raw)
        };

        let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        out.extend_from_slice(&digest.as_bytes()[..16]);
        out.extend_from_slice(payload);
        Ok(out)
    }

    /// Decodes and validates a `VICPMNF1` binary container.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN || &bytes[..8] != MAGIC {
            bail!("not a VICPMNF1 pipeline manifest");
        }
        let flags = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let raw_len = u64::from_le_bytes(bytes[12..20].try_into().unwrap()) as usize;
        if raw_len > MAX_RAW_BYTES {
            bail!("manifest uncompressed size ({raw_len} bytes) exceeds limit");
        }
        let expected_hash = &bytes[20..36];
        let payload = &bytes[HEADER_LEN..];

        let owned;
        let raw: &[u8] = if flags & FLAG_ZLIB != 0 {
            owned = inflate_exact(payload, raw_len)?;
            &owned
        } else {
            if payload.len() != raw_len {
                bail!("manifest payload length mismatch");
            }
            payload
        };

        if blake3::hash(raw).as_bytes()[..16] != *expected_hash {
            bail!("manifest checksum mismatch (corrupted file)");
        }

        let mut r = Reader(raw);
        let version = r.u32().context("missing manifest format version")?;
        if version != FORMAT_VERSION {
            bail!("unsupported manifest version {version}");
        }

        let drawn_n = r.u32().context("missing drawn count")? as usize;
        let mut drawn = Vec::with_capacity(drawn_n.min(65_536));
        for _ in 0..drawn_n {
            let key = r.str().context("truncated drawn key")?.to_owned();
            let votes = r.u32().context("truncated drawn vote count")?;
            drawn.push((key, votes));
        }

        let dispatched = read_str_list(&mut r, "dispatched")?;
        let quads = read_str_list(&mut r, "quads")?;

        let records_n = r.u32().context("missing records count")? as usize;
        let mut records = Vec::with_capacity(records_n.min(65_536));
        for _ in 0..records_n {
            let key = r.str().context("truncated record key")?.to_owned();
            let len = r.u32().context("truncated record length")? as usize;
            let body = r.bytes(len).context("truncated record body")?;
            if created::listed(body).is_none() {
                bail!("manifest contains invalid creation record for key {key}");
            }
            records.push((key, body.to_vec()));
        }

        if !r.0.is_empty() {
            bail!("trailing {} bytes in manifest payload", r.0.len());
        }

        Ok(Self { drawn, dispatched, quads, records })
    }
}

/// Exports a zero-bytecode PSO manifest from a local `cache/pipelines` folder.
/// Never reads `created-shaders.bin` or `blobs/`.
pub fn export_from_cache(cache_dir: &Path, out_path: &Path, used_only: bool) -> Result<ManifestStats> {
    if !cache_dir.is_dir() {
        bail!("pipeline cache directory does not exist: {}", cache_dir.display());
    }

    let drawn_text = std::fs::read_to_string(cache_dir.join(created::DRAWN_FILE)).unwrap_or_default();
    let (drawn_entries, _) = created::drawn_list(&drawn_text, usize::MAX, u32::MAX);
    let drawn: Vec<(String, u32)> = drawn_entries.into_iter().map(|(key, _)| (key, 1)).collect();

    let dispatched = read_lines_unique(&cache_dir.join(created::DISPATCHED_FILE));
    let quads = read_lines_unique(&cache_dir.join(created::QUADS_FILE));

    let created_bytes = std::fs::read(cache_dir.join(created::FILE)).unwrap_or_default();
    let (parsed, _) = created::parse_raw(&created_bytes);

    let quad_set: HashSet<&str> = quads.iter().map(String::as_str).collect();
    let mut keep_keys: HashSet<String> = HashSet::new();
    let mut quad_target_sets: HashSet<String> = HashSet::new();
    if used_only {
        for (k, _) in &drawn {
            keep_keys.insert(k.clone());
        }
        for k in &dispatched {
            keep_keys.insert(k.clone());
        }
        for k in &quads {
            keep_keys.insert(k.clone());
        }
        for (listed, _) in &parsed {
            let key = listed.key();
            if quad_set.contains(key.as_str())
                && let Some(g) = listed.graphics()
            {
                quad_target_sets.insert(g.target_set());
            }
        }
    }

    let mut seen_records: HashSet<String> = HashSet::new();
    let mut records: Vec<(String, Vec<u8>)> = Vec::new();
    for (listed, body) in parsed {
        let key = listed.key();
        if used_only {
            let needed_by_quad_target = !quad_target_sets.is_empty()
                && listed.graphics().is_some_and(|g| quad_target_sets.contains(&g.target_set()));
            if !keep_keys.contains(&key) && !needed_by_quad_target {
                continue;
            }
        }
        if seen_records.insert(key.clone()) {
            records.push((key, body.to_vec()));
        }
    }

    let manifest = PsoManifest { drawn, dispatched, quads, records };
    write_manifest_atomic(out_path, &manifest)
}

/// Merges multiple players' `pso-manifest.bin` exports into a ranked community bundle.
pub fn merge_files(inputs: &[PathBuf], out_path: &Path, drawn_cap: usize) -> Result<ManifestStats> {
    if inputs.is_empty() {
        bail!("no input manifest files given");
    }

    let mut drawn_votes: HashMap<String, u32> = HashMap::new();
    let mut dispatched_set: BTreeMap<String, ()> = BTreeMap::new();
    let mut quads_set: BTreeMap<String, ()> = BTreeMap::new();
    let mut records_map: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    for path in inputs {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let m = PsoManifest::decode(&bytes).with_context(|| format!("decoding {}", path.display()))?;
        for (key, votes) in m.drawn {
            let entry = drawn_votes.entry(key).or_insert(0);
            *entry = entry.saturating_add(votes.max(1));
        }
        for key in m.dispatched {
            dispatched_set.insert(key, ());
        }
        for key in m.quads {
            quads_set.insert(key, ());
        }
        for (key, body) in m.records {
            records_map.entry(key).or_insert(body);
        }
    }

    let mut drawn: Vec<(String, u32)> = drawn_votes.into_iter().collect();
    drawn.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drawn.truncate(drawn_cap);

    let manifest = PsoManifest {
        drawn,
        dispatched: dispatched_set.into_keys().collect(),
        quads: quads_set.into_keys().collect(),
        records: records_map.into_iter().collect(),
    };
    write_manifest_atomic(out_path, &manifest)
}

/// Reads and validates a manifest file, returning its summary counts.
pub fn inspect_file(path: &Path) -> Result<ManifestStats> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let m = PsoManifest::decode(&bytes).with_context(|| format!("decoding {}", path.display()))?;
    Ok(m.stats(bytes.len() as u64))
}

fn write_manifest_atomic(out_path: &Path, manifest: &PsoManifest) -> Result<ManifestStats> {
    let encoded = manifest.encode()?;
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = out_path.with_extension("bin.part");
    std::fs::write(&tmp, &encoded).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, out_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming {} to {}", tmp.display(), out_path.display()));
    }
    Ok(manifest.stats(encoded.len() as u64))
}

fn read_lines_unique(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if seen.insert(line.to_owned()) {
            out.push(line.to_owned());
        }
    }
    out
}

/// Resolves the runtime PSO manifest once for this process:
/// 1. `PORT_PSO_MANIFEST` (`0`/`off`/`none` disables; any other value names a file)
/// 2. `<pipeline_cache_dir>/pso-manifest.bin`
/// 3. `<exe_dir>/pso-manifest.bin`
pub(crate) fn seeded() -> &'static PsoManifest {
    static SEEDED: OnceLock<PsoManifest> = OnceLock::new();
    SEEDED.get_or_init(|| {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(raw) = std::env::var("PORT_PSO_MANIFEST") {
            let trimmed = raw.trim();
            if matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no" | "none") {
                tracing::info!("pso manifest: disabled via PORT_PSO_MANIFEST");
                return PsoManifest::default();
            }
            if !trimmed.is_empty() {
                candidates.push(PathBuf::from(trimmed));
            }
        }
        if let Some(dir) = super::blobs::dir() {
            candidates.push(dir.join(DEFAULT_FILE_NAME));
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            candidates.push(exe_dir.join(DEFAULT_FILE_NAME));
        }

        for path in candidates {
            if !path.is_file() {
                continue;
            }
            match std::fs::read(&path).map_err(anyhow::Error::from).and_then(|b| PsoManifest::decode(&b)) {
                Ok(manifest) => {
                    tracing::info!(
                        path = %path.display(),
                        drawn = manifest.drawn.len(),
                        dispatched = manifest.dispatched.len(),
                        quads = manifest.quads.len(),
                        records = manifest.records.len(),
                        "pso manifest: loaded community/seeded pipeline manifest"
                    );
                    return manifest;
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "pso manifest: ignored invalid manifest");
                }
            }
        }

        PsoManifest::default()
    })
}

fn inflate_exact(source: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut state = zlib_rs::Inflate::new(true, 15);
    let mut out = vec![0u8; expected_len];
    let mut scratch = [0u8; 1];
    let dest = if expected_len == 0 { &mut scratch[..] } else { &mut out[..] };
    let (mut in_pos, mut out_pos) = (0usize, 0usize);
    let status = loop {
        match state.decompress(&source[in_pos..], &mut dest[out_pos..], zlib_rs::InflateFlush::NoFlush) {
            Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
            Ok(zlib_rs::Status::Ok) => {
                let next_in = state.total_in() as usize;
                let next_out = state.total_out() as usize;
                if next_in == in_pos && next_out == out_pos {
                    break Ok(zlib_rs::Status::BufError);
                }
                in_pos = next_in;
                out_pos = next_out;
            }
            other => break other,
        }
    };
    let written = state.total_out() as usize;
    match status {
        Ok(zlib_rs::Status::StreamEnd) if written == expected_len => Ok(out),
        other => bail!("zlib decompress failed ({other:?}, wrote {written}, expected {expected_len})"),
    }
}

fn write_u32(out: &mut Vec<u8>, v: usize) -> Result<()> {
    let v = u32::try_from(v).context("manifest section exceeds u32")?;
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}

fn write_str(out: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u16::try_from(s.len()).context("manifest string exceeds u16")?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn write_str_list(out: &mut Vec<u8>, list: &[String]) -> Result<()> {
    write_u32(out, list.len())?;
    for s in list {
        write_str(out, s)?;
    }
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }

    fn u16(&mut self) -> Option<u16> {
        self.bytes(2).and_then(|b| b.try_into().ok()).map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes(4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes)
    }

    fn str(&mut self) -> Option<&'a str> {
        let len = usize::from(self.u16()?);
        std::str::from_utf8(self.bytes(len)?).ok()
    }
}

fn read_str_list(r: &mut Reader<'_>, name: &str) -> Result<Vec<String>> {
    let n = r.u32().with_context(|| format!("missing {name} count"))? as usize;
    let mut out = Vec::with_capacity(n.min(65_536));
    for _ in 0..n {
        out.push(r.str().with_context(|| format!("truncated {name} entry"))?.to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_record_body(stage: u8, hash: u64) -> Vec<u8> {
        let mut body = vec![1u8, stage];
        body.extend_from_slice(&hash.to_le_bytes());
        body.push(0); // non-stream
        body
    }

    #[test]
    fn manifest_round_trips_and_rejects_corruption() {
        let m = PsoManifest {
            drawn: vec![("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(), 7)],
            dispatched: vec!["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()],
            quads: vec!["cccccccccccccccccccccccccccccccc".to_owned()],
            records: vec![(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                synthetic_record_body(5, 0x0123_4567_89ab_cdef),
            )],
        };
        let mut bytes = m.encode().unwrap();
        let decoded = PsoManifest::decode(&bytes).unwrap();
        assert_eq!(decoded, m);

        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(PsoManifest::decode(&bytes).is_err());
    }

    #[test]
    fn export_skips_shader_containers_and_merge_ranks_by_votes() {
        let base = std::env::temp_dir().join(format!("larp-manifest-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let c1 = base.join("cache1");
        let c2 = base.join("cache2");
        std::fs::create_dir_all(&c1).unwrap();
        std::fs::create_dir_all(&c2).unwrap();

        // Populate a dummy created-shaders.bin with recognizable bytes that must NEVER appear in output.
        std::fs::write(c1.join("created-shaders.bin"), b"SECRET_SHADER_BYTECODE_MUST_NOT_LEAK").unwrap();

        // Write valid VICPSOS1 records for two compute pipelines.
        let rec_a = synthetic_record_body(5, 0x1111_2222_3333_4444);
        let rec_b = synthetic_record_body(5, 0x5555_6666_7777_8888);
        let listed_a = created::listed(&rec_a).unwrap();
        let listed_b = created::listed(&rec_b).unwrap();
        let key_a = listed_a.key();
        let key_b = listed_b.key();

        let mut bin = created::TAG.to_vec();
        for body in [&rec_a, &rec_b] {
            bin.extend_from_slice(&(body.len() as u32).to_le_bytes());
            bin.extend_from_slice(body);
        }
        std::fs::write(c1.join(created::FILE), &bin).unwrap();
        std::fs::write(c2.join(created::FILE), &bin).unwrap();

        std::fs::write(c1.join(created::DRAWN_FILE), format!("{key_a} 1\n{key_b} 1\n")).unwrap();
        std::fs::write(c2.join(created::DRAWN_FILE), format!("{key_b} 1\n")).unwrap();
        std::fs::write(c1.join(created::DISPATCHED_FILE), format!("{key_a}\n")).unwrap();
        std::fs::write(c2.join(created::QUADS_FILE), format!("{key_b}\n")).unwrap();

        let m1 = base.join("m1.bin");
        let m2 = base.join("m2.bin");
        let merged = base.join("merged.bin");

        let s1 = export_from_cache(&c1, &m1, true).unwrap();
        assert_eq!(s1.drawn, 2);
        assert_eq!(s1.records, 2);
        let m1_bytes = std::fs::read(&m1).unwrap();
        assert!(!m1_bytes.windows(14).any(|w| w == b"SECRET_SHADER_"));

        export_from_cache(&c2, &m2, true).unwrap();
        let ms = merge_files(&[m1, m2], &merged, 10).unwrap();
        assert_eq!(ms.drawn, 2);
        assert_eq!(ms.dispatched, 1);
        assert_eq!(ms.quads, 1);
        assert_eq!(ms.records, 2);

        let loaded = PsoManifest::decode(&std::fs::read(&merged).unwrap()).unwrap();
        // `key_b` appeared in both exports (2 votes) while `key_a` appeared in one (1 vote).
        assert_eq!(loaded.drawn, vec![(key_b, 2), (key_a, 1)]);

        let _ = std::fs::remove_dir_all(&base);
    }
}
