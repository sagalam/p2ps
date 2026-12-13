//! `p2ps bench` — 이 PC가 압축하고 푸는 속도를 잰다 (v0.5.6, 압축 2단계 관문 3 "노트북 압축 풀기 속도").
//!
//! - 네트워크를 쓰지 않는 혼자 도는 명령이다. 전송·프로토콜은 그대로이고, brotli·xz·스트림 문맥은
//!   2단계 후보라 **여기서만** 쓴다(전송에는 아직 없음).
//! - 파일을 전송과 같은 규칙으로 청크로 나눈다: 기본 공식(D14, 128 KiB~16 MiB), 8 MiB 이상이고 잘 줄어드는
//!   파일은 1 MiB(v0.5.2). 청크마다 따로 압축하고, 원본의 95% 이상이면 그 청크는 원본(C5).
//! - 방식마다 잰다: 압축률, 압축 MB/s(작업자 N개), 풀기 MB/s(1개·N개). 속도는 모두 **원본 바이트** 기준.
//!   - 받는 쪽 한계 = 풀기(N) ÷ 압축률 × 8 → 이 PC가 받는 쪽일 때 풀기가 따라갈 수 있는 회선 속도(Mbps).
//!   - 보내는 쪽 한계 = 압축(N) ÷ 압축률 × 8 → 이 PC가 보내는 쪽일 때 압축이 따라갈 수 있는 회선 속도.
//! - 스트림 문맥(C13 후보): 청크를 파일 순서대로 4등분해 스트림 4개에 나누고, 스트림마다 zstd 문맥 하나를
//!   이어 쓰며 청크마다 flush. 받는 쪽도 스트림마다 문맥 하나로 도착 순서대로 푼다.
//! - 로그에는 폴더 이름만 남긴다(전체 경로·파일 이름·사용자 이름은 남기지 않음).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Result, bail};
use p2ps_core::chunk;
use p2ps_core::compress::{self, Codec};

use crate::log::Log;

/// 시험할 압축 방식.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Lz4,
    Zstd(i32),
    Brotli(u32),
    Xz(u32),
    /// 스트림마다 zstd 문맥을 이어 쓰는 방식 (C13 후보).
    ZstdStream(i32),
}

impl Method {
    pub fn label(self) -> String {
        match self {
            Method::Lz4 => "lz4".into(),
            Method::Zstd(l) => format!("zstd {l}"),
            Method::Brotli(q) => format!("brotli {q}"),
            Method::Xz(p) => format!("xz {p}"),
            Method::ZstdStream(l) => format!("zstd {l} 스트림 문맥"),
        }
    }

    /// 지금 전송(v0.5.x)에 이미 있는 방식인지.
    pub fn in_transfer(self) -> bool {
        matches!(self, Method::Lz4 | Method::Zstd(_))
    }

    fn is_stream(self) -> bool {
        matches!(self, Method::ZstdStream(_))
    }
}

/// 기본으로 재는 방식 (가벼움 → 무거움, 그다음 2단계 후보).
pub const METHODS: [Method; 13] = [
    Method::Lz4,
    Method::Zstd(1),
    Method::Zstd(3),
    Method::Zstd(6),
    Method::Zstd(9),
    Method::Zstd(13),
    Method::Zstd(19),
    Method::Brotli(5),
    Method::Brotli(9),
    Method::Xz(1),
    Method::Xz(6),
    Method::ZstdStream(9),
    Method::ZstdStream(19),
];

/// 전송의 데이터 스트림 수와 같게.
pub const STREAMS: usize = 4;
/// 묶음 하나에서 읽는 최대 크기 (메모리·시간 상한).
pub const GROUP_CAP: u64 = 512 * 1024 * 1024;
/// brotli 창 크기 (샌드박스 실측 v1.1 §8.5와 같게).
const BROTLI_LGWIN: i32 = 22;
/// 한 번 재는 데 이보다 오래 걸리면 반복하지 않는다.
const REPEAT_UNDER_SECS: f64 = 1.0;
/// 표의 방식 이름 칸 너비 (한글 두 칸).
const NAME_W: usize = 23;
/// 이보다 덜 줄면 "압축할 가치 없음"으로 본다 (원본의 95% = 1.053배, C5와 같은 기준).
pub const MIN_USEFUL_RATIO: f64 = 1.0 / 0.95;
/// 결과를 정리할 회선 속도 (Mbps): 공용 중계, 지금 집 LAN, 기가비트.
pub const LINES_MBPS: [(f64, &str); 3] = [(1.0, "1 Mbps(중계)"), (100.0, "100 Mbps"), (1000.0, "1 Gbps")];

// ───────────────────────── 묶음 (폴더) ─────────────────────────

/// 함께 재는 파일 묶음. 이름은 폴더 이름만.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSpec {
    pub name: String,
    pub files: Vec<PathBuf>,
}

/// 인자를 묶음으로 나눈다.
/// - 폴더 안에 하위 폴더가 있으면 하위 폴더마다 한 묶음(시험 세트 `p2ps_test` → 1·2·3). 그 폴더 바로 아래 파일은 뺀다.
/// - 하위 폴더가 없으면 그 폴더가 한 묶음.
/// - 파일 인자들은 모아서 한 묶음.
///
/// 돌려주는 두 번째 값은 뺀 파일 수.
pub fn collect_groups(paths: &[PathBuf]) -> Result<(Vec<GroupSpec>, usize)> {
    let mut groups = Vec::new();
    let mut loose = Vec::new();
    let mut skipped = 0;
    for p in paths {
        let Ok(meta) = fs::metadata(p) else {
            bail!("'{}'을(를) 찾을 수 없어요.", short_name(p));
        };
        if meta.is_file() {
            loose.push(p.clone());
            continue;
        }
        let (mut subdirs, mut top_files) = (Vec::new(), 0usize);
        for e in fs::read_dir(p)?.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => subdirs.push(e.path()),
                Ok(t) if t.is_file() => top_files += 1,
                _ => {}
            }
        }
        subdirs.sort();
        if subdirs.is_empty() {
            groups.push(GroupSpec { name: short_name(p), files: walk(p) });
        } else {
            skipped += top_files;
            for d in subdirs {
                let files = walk(&d);
                if !files.is_empty() {
                    groups.push(GroupSpec { name: short_name(&d), files });
                }
            }
        }
    }
    if !loose.is_empty() {
        groups.push(GroupSpec { name: format!("파일 {}개", loose.len()), files: loose });
    }
    groups.retain(|g| !g.files.is_empty());
    Ok((groups, skipped))
}

/// 폴더 아래 모든 파일(이름순, 하위 폴더 포함).
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut entries: Vec<_> = match fs::read_dir(dir) {
        Ok(rd) => rd.flatten().collect(),
        Err(_) => return out,
    };
    entries.sort_by_key(|e| e.path());
    for e in entries {
        match e.file_type() {
            Ok(t) if t.is_dir() => out.extend(walk(&e.path())),
            Ok(t) if t.is_file() => out.push(e.path()),
            _ => {}
        }
    }
    out
}

fn short_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

/// 읽어 들여 청크로 나눈 묶음.
pub struct Group {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    pub chunks: Vec<Vec<u8>>,
    /// 청크 크기 → 개수.
    pub sizes: BTreeMap<u32, usize>,
    /// 상한(512 MiB)에 걸려 일부만 읽었는지.
    pub truncated: bool,
}

/// 전송과 같은 청크 크기: 기본 공식, 8 MiB 이상이고 1/3·2/3 위치 128 KiB가 zstd 1로 1.5배 넘게 줄면 1 MiB.
pub fn plan_chunk_size(data: &[u8]) -> u32 {
    let size = data.len() as u64;
    let base = chunk::chunk_size(size);
    if size >= chunk::WIDE_MIN_FILE && (base as u64) < chunk::WIDE_CHUNK && widens(data) {
        chunk::wide_chunk_size(size)
    } else {
        base
    }
}

fn widens(data: &[u8]) -> bool {
    const SAMPLE: usize = 128 * 1024;
    let (mut orig, mut packed) = (0usize, 0usize);
    for k in 1..=2 {
        let off = data.len() * k / 3;
        let piece = &data[off..(off + SAMPLE).min(data.len())];
        orig += piece.len();
        packed += Codec::Zstd(1).compress(piece).len();
    }
    packed > 0 && orig as f64 / packed as f64 >= 1.5
}

/// 파일을 읽어 청크로 나눈다. `quick`이면 파일 4개 중 1개만(파일은 통째로).
pub fn load_group(spec: &GroupSpec, quick: bool) -> Result<Group> {
    let mut g = Group {
        name: spec.name.clone(),
        files: 0,
        bytes: 0,
        chunks: Vec::new(),
        sizes: BTreeMap::new(),
        truncated: false,
    };
    for (i, f) in spec.files.iter().enumerate() {
        if quick && !i.is_multiple_of(4) {
            continue;
        }
        let Ok(data) = fs::read(f) else { continue };
        if g.bytes + data.len() as u64 > GROUP_CAP && g.files > 0 {
            g.truncated = true;
            break;
        }
        g.files += 1;
        g.bytes += data.len() as u64;
        if data.is_empty() {
            continue;
        }
        let cs = plan_chunk_size(&data);
        for c in data.chunks(cs as usize) {
            g.chunks.push(c.to_vec());
        }
        *g.sizes.entry(cs).or_default() += data.len().div_ceil(cs as usize);
    }
    Ok(g)
}

// ───────────────────────── 압축·풀기 ─────────────────────────

/// 청크 하나를 압축한다 (청크마다 따로인 방식). 원본의 95% 이상이면 `None` → 원본으로 보냄.
pub fn pack(m: Method, data: &[u8]) -> Option<Vec<u8>> {
    let out = match m {
        Method::Lz4 => Codec::Lz4.compress(data),
        Method::Zstd(l) => Codec::Zstd(l).compress(data),
        Method::Brotli(q) => brotli_pack(data, q),
        Method::Xz(p) => xz_pack(data, p)?,
        Method::ZstdStream(_) => unreachable!("스트림 방식은 pack_streams"),
    };
    compress::worth_it(data.len(), out.len()).then_some(out)
}

/// 압축한 청크를 푼다. 정확히 `want` 바이트가 아니면 `None`.
pub fn unpack(m: Method, data: &[u8], want: usize) -> Option<Vec<u8>> {
    match m {
        Method::Lz4 => compress::decompress(compress::ID_LZ4, data, want),
        Method::Zstd(_) => compress::decompress(compress::ID_ZSTD, data, want),
        Method::Brotli(_) => {
            let mut out = Vec::with_capacity(want);
            brotli::BrotliDecompress(&mut &data[..], &mut out).ok()?;
            (out.len() == want).then_some(out)
        }
        Method::Xz(_) => xz_unpack(data, want),
        Method::ZstdStream(_) => unreachable!("스트림 방식은 unpack_stream"),
    }
}

fn brotli_pack(data: &[u8], quality: u32) -> Vec<u8> {
    let params = brotli::enc::BrotliEncoderParams {
        quality: quality as i32,
        lgwin: BROTLI_LGWIN,
        size_hint: data.len(),
        ..Default::default()
    };
    let mut out = Vec::with_capacity(data.len() / 2 + 64);
    match brotli::enc::BrotliCompress(&mut &data[..], &mut out, &params) {
        Ok(_) => out,
        Err(_) => data.to_vec(),
    }
}

/// xz(.xz 컨테이너, 체크 없음 — 청크 무결성은 BLAKE3가 따로 맡으므로).
fn xz_pack(data: &[u8], preset: u32) -> Option<Vec<u8>> {
    use liblzma::stream::{Action, Check, Status, Stream};
    let mut s = Stream::new_easy_encoder(preset, Check::None).ok()?;
    let mut out = Vec::with_capacity(data.len() / 2 + 4096);
    loop {
        let consumed = s.total_in() as usize;
        let before = (s.total_in(), s.total_out());
        match s.process_vec(&data[consumed..], &mut out, Action::Finish).ok()? {
            Status::StreamEnd => return Some(out),
            _ => {
                if out.len() == out.capacity() {
                    out.reserve(out.capacity().max(4096));
                } else if (s.total_in(), s.total_out()) == before {
                    return None;
                }
            }
        }
    }
}

fn xz_unpack(data: &[u8], want: usize) -> Option<Vec<u8>> {
    use liblzma::stream::{Action, Status, Stream};
    let mut s = Stream::new_stream_decoder(u64::MAX, 0).ok()?;
    // 원본 길이까지만 (압축 폭탄 방지와 같은 원칙) — 넘치려 하면 실패.
    let mut out = Vec::with_capacity(want + 1);
    loop {
        let consumed = s.total_in() as usize;
        let before = (s.total_in(), s.total_out());
        match s.process_vec(&data[consumed..], &mut out, Action::Finish).ok()? {
            Status::StreamEnd => return (out.len() == want).then_some(out),
            _ => {
                if out.len() > want || (s.total_in(), s.total_out()) == before {
                    return None;
                }
            }
        }
    }
}

/// 스트림 문맥: 청크들을 한 문맥으로 이어 압축하며 청크마다 flush → 청크마다 조각 하나.
pub fn pack_stream(level: i32, chunks: &[&[u8]]) -> Option<Vec<Vec<u8>>> {
    use zstd::stream::raw::{Encoder, InBuffer, Operation, OutBuffer};
    let mut enc = Encoder::new(level).ok()?;
    let mut pieces = Vec::with_capacity(chunks.len());
    for c in chunks {
        let mut out: Vec<u8> = Vec::with_capacity(zstd::zstd_safe::compress_bound(c.len()) + 64);
        let mut inb = InBuffer::around(c);
        while inb.pos() < c.len() {
            if out.len() == out.capacity() {
                out.reserve(4096);
            }
            let pos = out.len();
            let mut ob = OutBuffer::around_pos(&mut out, pos);
            enc.run(&mut inb, &mut ob).ok()?;
        }
        loop {
            if out.len() == out.capacity() {
                out.reserve(4096);
            }
            let pos = out.len();
            let mut ob = OutBuffer::around_pos(&mut out, pos);
            if enc.flush(&mut ob).ok()? == 0 {
                break;
            }
        }
        pieces.push(out);
    }
    Some(pieces)
}

/// 스트림 문맥 풀기: 조각을 도착 순서대로 한 문맥으로 푼다. 조각마다 정확히 `wants[i]` 바이트여야 한다.
pub fn unpack_stream(pieces: &[Vec<u8>], wants: &[usize]) -> Option<Vec<Vec<u8>>> {
    use zstd::stream::raw::{Decoder, InBuffer, Operation, OutBuffer};
    let mut dec = Decoder::new().ok()?;
    let mut outs = Vec::with_capacity(pieces.len());
    for (p, &want) in pieces.iter().zip(wants) {
        // 한 바이트 여유: 원본보다 크게 풀리면 그 바이트가 채워져 실패로 드러난다.
        let mut out: Vec<u8> = Vec::with_capacity(want + 1);
        let mut inb = InBuffer::around(p);
        loop {
            let pos = out.len();
            let before = (inb.pos(), pos);
            {
                let mut ob = OutBuffer::around_pos(&mut out, pos);
                dec.run(&mut inb, &mut ob).ok()?;
            }
            if out.len() > want {
                return None;
            }
            // 입력을 다 먹고 더 나올 것도 없을 때까지 (flush한 조각이라 이 청크 몫은 모두 나온다).
            if (inb.pos(), out.len()) == before {
                break;
            }
        }
        if inb.pos() != p.len() || out.len() != want {
            return None;
        }
        outs.push(out);
    }
    Some(outs)
}

// ───────────────────────── 재기 ─────────────────────────

/// 방식 하나를 잰 결과 (속도는 원본 바이트 기준 MB/s, MB = 1,000,000바이트).
#[derive(Debug, Clone)]
pub struct Row {
    pub method: Method,
    pub orig: u64,
    pub packed: u64,
    pub raw_chunks: usize,
    pub comp_mbs: f64,
    pub dec1_mbs: f64,
    pub decn_mbs: f64,
    /// 푼 결과가 원본과 모두 같았는지.
    pub ok: bool,
}

impl Row {
    pub fn ratio(&self) -> f64 {
        if self.packed == 0 { 1.0 } else { self.orig as f64 / self.packed as f64 }
    }
    /// 이 PC가 받는 쪽일 때 풀기가 따라갈 수 있는 회선 속도(Mbps).
    pub fn recv_limit_mbps(&self) -> f64 {
        self.decn_mbs / self.ratio() * 8.0
    }
    /// 이 PC가 보내는 쪽일 때 압축이 따라갈 수 있는 회선 속도(Mbps).
    pub fn send_limit_mbps(&self) -> f64 {
        self.comp_mbs / self.ratio() * 8.0
    }
}

/// 청크마다 따로인 방식의 압축 결과 (None = 원본으로 보냄).
type Packed = Vec<Option<Vec<u8>>>;

/// `threads`개 작업자로 `n`개 일을 나눠 한다 (다음 번호를 가져가는 방식).
fn par_map<T: Send>(n: usize, threads: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let slots: Vec<Mutex<Option<T>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads.clamp(1, n.max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let v = f(i);
                    *slots[i].lock().expect("slot") = Some(v);
                }
            });
        }
    });
    slots.into_iter().map(|m| m.into_inner().expect("slot").expect("done")).collect()
}

/// 한 번 재고, 짧으면 두 번 더 재서 중간값(초).
fn timed<T>(mut f: impl FnMut() -> T) -> (f64, T) {
    let t = Instant::now();
    let first = f();
    let s1 = t.elapsed().as_secs_f64();
    if s1 >= REPEAT_UNDER_SECS {
        return (s1, first);
    }
    let mut times = vec![s1];
    for _ in 0..2 {
        let t = Instant::now();
        let _ = f();
        times.push(t.elapsed().as_secs_f64());
    }
    times.sort_by(|a, b| a.total_cmp(b));
    (times[1], first)
}

fn mbs(bytes: u64, secs: f64) -> f64 {
    bytes as f64 / secs.max(1e-9) / 1e6
}

/// 묶음 하나에서 방식 하나를 잰다.
pub fn measure(m: Method, chunks: &[Vec<u8>], threads: usize) -> Row {
    let orig: u64 = chunks.iter().map(|c| c.len() as u64).sum();
    if m.is_stream() {
        return measure_stream(m, chunks, threads, orig);
    }
    let n = chunks.len();
    let (csecs, packed): (f64, Packed) = timed(|| par_map(n, threads, |i| pack(m, &chunks[i])));
    let total_packed: u64 =
        packed.iter().zip(chunks).map(|(p, c)| p.as_ref().map_or(c.len(), Vec::len) as u64).sum();
    let raw_chunks = packed.iter().filter(|p| p.is_none()).count();
    let undo = |i: usize| -> Option<Vec<u8>> {
        match &packed[i] {
            Some(p) => unpack(m, p, chunks[i].len()),
            None => Some(chunks[i].clone()),
        }
    };
    // 1개로 풀기 (처음 한 번은 원본과 비교).
    let (d1secs, firsts) = timed(|| (0..n).map(undo).collect::<Vec<_>>());
    let ok = firsts.iter().zip(chunks).all(|(o, c)| o.as_deref() == Some(c.as_slice()));
    drop(firsts);
    let (dnsecs, _) = timed(|| par_map(n, threads, undo).len());
    Row {
        method: m,
        orig,
        packed: total_packed,
        raw_chunks,
        comp_mbs: mbs(orig, csecs),
        dec1_mbs: mbs(orig, d1secs),
        decn_mbs: mbs(orig, dnsecs),
        ok,
    }
}

fn measure_stream(m: Method, chunks: &[Vec<u8>], threads: usize, orig: u64) -> Row {
    let Method::ZstdStream(level) = m else { unreachable!() };
    // 파일 순서대로 4등분 → 스트림 4개 (같은 파일의 청크가 같은 스트림에 이어서 들어감).
    let n = chunks.len();
    let bounds: Vec<(usize, usize)> = (0..STREAMS).map(|k| (n * k / STREAMS, n * (k + 1) / STREAMS)).collect();
    let streams: Vec<Vec<&[u8]>> =
        bounds.iter().map(|&(a, b)| chunks[a..b].iter().map(|c| c.as_slice()).collect()).collect();
    let workers = threads.min(STREAMS);
    let (csecs, packed) = timed(|| par_map(STREAMS, workers, |k| pack_stream(level, &streams[k])));
    let Some(packed): Option<Vec<Vec<Vec<u8>>>> = packed.into_iter().collect() else {
        return Row { method: m, orig, packed: orig, raw_chunks: 0, comp_mbs: 0.0, dec1_mbs: 0.0, decn_mbs: 0.0, ok: false };
    };
    let total_packed: u64 = packed.iter().flatten().map(|p| p.len() as u64).sum();
    let wants: Vec<Vec<usize>> = streams.iter().map(|s| s.iter().map(|c| c.len()).collect()).collect();
    let undo = |k: usize| unpack_stream(&packed[k], &wants[k]);
    let (d1secs, firsts) = timed(|| (0..STREAMS).map(undo).collect::<Vec<_>>());
    let ok = firsts.iter().zip(&streams).all(|(o, s)| {
        o.as_ref().is_some_and(|outs| outs.len() == s.len() && outs.iter().zip(s).all(|(a, b)| a.as_slice() == *b))
    });
    drop(firsts);
    let (dnsecs, _) = timed(|| par_map(STREAMS, workers, undo).len());
    Row {
        method: m,
        orig,
        packed: total_packed,
        raw_chunks: 0,
        comp_mbs: mbs(orig, csecs),
        dec1_mbs: mbs(orig, d1secs),
        decn_mbs: mbs(orig, dnsecs),
        ok,
    }
}

// ───────────────────────── 정리 ─────────────────────────

/// 회선마다, 압축률이 가장 높은 방식 중 `limit`이 그 회선 이상인 것.
pub fn best_for_line(rows: &[Row], line_mbps: f64, limit: impl Fn(&Row) -> f64) -> Option<&Row> {
    rows.iter()
        .filter(|r| r.ok && r.ratio() >= MIN_USEFUL_RATIO && limit(r) >= line_mbps)
        .max_by(|a, b| a.ratio().total_cmp(&b.ratio()))
}

/// 한글은 화면에서 두 칸을 차지한다.
pub fn display_width(s: &str) -> usize {
    s.chars().map(|c| if ('\u{1100}'..='\u{11FF}').contains(&c) || ('\u{AC00}'..='\u{D7A3}').contains(&c) { 2 } else { 1 }).sum()
}

fn pad(s: &str, width: usize) -> String {
    let w = display_width(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(w)))
}

fn rpad(s: &str, width: usize) -> String {
    let w = display_width(s);
    format!("{}{s}", " ".repeat(width.saturating_sub(w)))
}

/// 속도 글자: 100 이상 정수, 10 이상 소수 한 자리, 그 밑 두 자리. 천 단위 쉼표.
pub fn speed(v: f64) -> String {
    if v >= 100.0 {
        commas(v.round() as u64)
    } else if v >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn table_header(threads: usize) -> String {
    format!(
        "{}{}{}{}{}{}{}",
        pad("방식", NAME_W),
        rpad("압축률", 9),
        rpad(&format!("압축({threads})"), 11),
        rpad("풀기(1)", 11),
        rpad(&format!("풀기({threads})"), 11),
        rpad("받는 쪽 한계", 16),
        rpad("보내는 쪽 한계", 16),
    )
}

pub fn table_row(r: &Row) -> String {
    let mut name = r.method.label();
    if !r.method.in_transfer() {
        name.push_str(" *");
    }
    let mut line = format!(
        "{}{}{}{}{}{}{}",
        pad(&name, NAME_W),
        rpad(&format!("{:.2}배", r.ratio()), 9),
        rpad(&speed(r.comp_mbs), 11),
        rpad(&speed(r.dec1_mbs), 11),
        rpad(&speed(r.decn_mbs), 11),
        rpad(&format!("{} Mbps", speed(r.recv_limit_mbps())), 16),
        rpad(&format!("{} Mbps", speed(r.send_limit_mbps())), 16),
    );
    if r.raw_chunks > 0 {
        line.push_str(&format!("  (원본 청크 {}개)", r.raw_chunks));
    }
    if !r.ok {
        line.push_str("  ⚠ 푼 결과가 원본과 다름");
    }
    line
}

fn summary_lines(rows: &[Row]) -> Vec<String> {
    let pick = |limit: &dyn Fn(&Row) -> f64| -> String {
        LINES_MBPS
            .iter()
            .map(|&(line, name)| {
                let best = best_for_line(rows, line, limit).map_or("압축 안 함(원본이 나음)".to_string(), |r| {
                    format!("{} {:.2}배", r.method.label(), r.ratio())
                });
                format!("{name} → {best}")
            })
            .collect::<Vec<_>>()
            .join(" · ")
    };
    vec![
        format!("  이 PC가 받는 쪽일 때(풀기만 따짐) 가장 많이 줄이는 방식: {}", pick(&|r: &Row| r.recv_limit_mbps())),
        format!("  이 PC가 보내는 쪽일 때(압축만 따짐) 가장 많이 줄이는 방식: {}", pick(&|r: &Row| r.send_limit_mbps())),
    ]
}

// ───────────────────────── PC 정보 ─────────────────────────

pub struct Machine {
    pub cpu: String,
    pub cores: usize,
    pub power: String,
    pub os: String,
}

pub fn machine() -> Machine {
    Machine {
        cpu: cpu_name().unwrap_or_else(|| "알 수 없음".into()),
        cores: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        power: power_state(),
        os: os_name(),
    }
}

#[cfg(windows)]
fn reg_string(subkey: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (k, v) = (wide(subkey), wide(value));
    let mut buf = vec![0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: 버퍼와 크기를 맞게 넘기고, 문자열 두 개는 NUL로 끝난다.
    let rc = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
    };
    if rc != 0 {
        return None;
    }
    let n = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]).trim().to_string())
}

#[cfg(windows)]
fn cpu_name() -> Option<String> {
    reg_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString")
}

#[cfg(not(windows))]
fn cpu_name() -> Option<String> {
    let info = fs::read_to_string("/proc/cpuinfo").ok()?;
    info.lines().find_map(|l| l.strip_prefix("model name").and_then(|r| r.split(':').nth(1)).map(|s| s.trim().to_string()))
}

#[cfg(windows)]
fn power_state() -> String {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: 구조체를 0으로 채워 넘기면 Windows가 채운다.
    let mut st: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { GetSystemPowerStatus(&mut st) } == 0 {
        return "알 수 없음".into();
    }
    let no_battery = st.BatteryFlag == 128;
    match st.ACLineStatus {
        1 if no_battery => "전원 연결(배터리 없는 PC)".into(),
        1 => format!("충전기 연결 · 배터리 {}%", st.BatteryLifePercent),
        0 => format!("배터리 · {}%", st.BatteryLifePercent),
        _ => "알 수 없음".into(),
    }
}

#[cfg(not(windows))]
fn power_state() -> String {
    let Ok(rd) = fs::read_dir("/sys/class/power_supply") else { return "알 수 없음".into() };
    for e in rd.flatten() {
        let p = e.path();
        if fs::read_to_string(p.join("type")).is_ok_and(|t| t.trim() == "Mains") {
            return match fs::read_to_string(p.join("online")).map(|s| s.trim().to_string()).as_deref() {
                Ok("1") => "충전기 연결".into(),
                Ok("0") => "배터리".into(),
                _ => "알 수 없음".into(),
            };
        }
    }
    "알 수 없음".into()
}

#[cfg(windows)]
fn os_name() -> String {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let product = reg_string(key, "ProductName").unwrap_or_else(|| "Windows".into());
    let display = reg_string(key, "DisplayVersion").unwrap_or_default();
    let build = reg_string(key, "CurrentBuild").unwrap_or_default();
    // Windows 11도 ProductName이 "Windows 10 …"으로 남아 있어 빌드 번호로 고친다.
    let product = match build.parse::<u32>() {
        Ok(b) if b >= 22000 => product.replacen("Windows 10", "Windows 11", 1),
        _ => product,
    };
    format!("{product} {display} (빌드 {build})").replace("  ", " ")
}

#[cfg(not(windows))]
fn os_name() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

// ───────────────────────── 명령 ─────────────────────────

pub struct Opts {
    pub paths: Vec<PathBuf>,
    pub threads: Option<usize>,
    pub quick: bool,
    pub log_dir: PathBuf,
    pub no_log: bool,
}

/// `p2ps bench`. 종료 코드: 0 성공 · 1 오류 · 2 푼 결과가 원본과 다른 방식이 있음.
pub fn run(o: Opts) -> Result<i32> {
    let (specs, skipped) = collect_groups(&o.paths)?;
    if specs.is_empty() {
        bail!("잴 파일이 없어요. 시험 세트 폴더(예: p2ps_test)를 주세요.");
    }
    let mach = machine();
    let threads = o.threads.unwrap_or(STREAMS.min(mach.cores)).max(1);
    let log = Log::open("bench", &o.log_dir, !o.no_log)?;
    log.say(&format!("P2PS {} 압축 속도 재기 (bench)", p2ps_core::VERSION));
    log.say(&format!("CPU: {} · 논리 코어 {} · 작업자 {threads}", mach.cpu, mach.cores));
    log.say(&format!("OS: {} · 전원: {}", mach.os, mach.power));
    log.say(&format!(
        "코덱: zstd {} · lz4_flex · brotli(Rust) · xz(liblzma) · 청크는 전송과 같은 규칙{}",
        zstd::zstd_safe::version_string(),
        if o.quick { " · 빠르게(파일 4개 중 1개)" } else { "" }
    ));
    if mach.power.starts_with("배터리") {
        log.say("※ 배터리로 재고 있어요. 노트북은 충전기를 꽂으면 더 빠를 수 있어요(둘 다 재 두면 좋아요).");
    }
    if skipped > 0 {
        log.say(&format!("※ 폴더 바로 아래 파일 {skipped}개는 뺐어요(하위 폴더마다 따로 재요)."));
    }
    log.say("※ 다른 프로그램을 끄고 재면 결과가 고르게 나와요. 묶음마다 약 30초~2분 걸려요.");
    log.say("");

    let started = Instant::now();
    let mut bad = false;
    for spec in &specs {
        let g = load_group(spec, o.quick)?;
        let sizes = g
            .sizes
            .iter()
            .map(|(cs, n)| format!("{} {n}", chunk_label(*cs)))
            .collect::<Vec<_>>()
            .join(" · ");
        log.say(&format!(
            "── {}: 파일 {}개 · {:.2} MB · 청크 {}개 ({sizes}){} ──",
            g.name,
            g.files,
            g.bytes as f64 / 1e6,
            g.chunks.len(),
            if g.truncated { " · 512 MiB까지만" } else { "" }
        ));
        if g.chunks.is_empty() {
            log.say("  (내용이 있는 파일이 없어요)");
            log.say("");
            continue;
        }
        log.say(&table_header(threads));
        let mut rows = Vec::new();
        for m in METHODS {
            log.status(&format!("  재는 중: {} …", m.label()));
            let r = measure(m, &g.chunks, threads);
            bad |= !r.ok;
            log.say_over(&table_row(&r));
            rows.push(r);
        }
        for l in summary_lines(&rows) {
            log.say(&l);
        }
        log.say("");
    }
    log.say("읽는 법: 속도는 원본 기준 MB/s(MB = 100만 바이트). 받는 쪽 한계 = 풀기(작업자) ÷ 압축률 × 8,");
    log.say("        보내는 쪽 한계 = 압축(작업자) ÷ 압축률 × 8 — 그 회선보다 빨라야 압축이 병목이 안 돼요.");
    log.say("        * = 지금 전송에는 없는 2단계 후보. 원본의 95% 이상으로만 줄어드는 청크는 원본으로 셈.");
    log.say(&format!("걸린 시간 {:.0}초", started.elapsed().as_secs_f64()));
    if let Some(p) = log.path() {
        println!("\n결과를 저장했어요: {}", p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
    }
    Ok(if bad { 2 } else { 0 })
}

fn chunk_label(cs: u32) -> String {
    if cs >= 1024 * 1024 { format!("{} MiB", cs / (1024 * 1024)) } else { format!("{} KiB", cs / 1024) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        let mut i = 0u64;
        while v.len() < n {
            v.extend_from_slice(format!("line {i}: fn compress(level: i32) -> Vec<u8> {{ /* {} */ }}\n", i % 97).as_bytes());
            i += 1;
        }
        v.truncate(n);
        v
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn every_method_round_trips_text() {
        let data = text(300_000);
        for m in METHODS.into_iter().filter(|m| !m.is_stream()) {
            let p = pack(m, &data).unwrap_or_else(|| panic!("{} 텍스트가 줄어야 함", m.label()));
            assert!(p.len() < data.len() / 2, "{}", m.label());
            assert_eq!(unpack(m, &p, data.len()).as_deref(), Some(data.as_slice()), "{}", m.label());
            // 원본 길이가 다르면 실패해야 한다 (폭탄 방지 원칙).
            assert!(unpack(m, &p, data.len() - 1).is_none(), "{} 짧은 want", m.label());
        }
    }

    #[test]
    fn noise_stays_raw() {
        let data = noise(200_000);
        for m in METHODS.into_iter().filter(|m| !m.is_stream()) {
            assert!(pack(m, &data).is_none(), "{} 무작위는 원본으로", m.label());
        }
    }

    #[test]
    fn stream_context_round_trips_and_helps() {
        // 비슷한 청크 여럿: 문맥을 이어 쓰면 따로 압축보다 작아야 한다.
        let base = text(64 * 1024);
        let chunks: Vec<Vec<u8>> = (0..8)
            .map(|k| {
                let mut c = base.clone();
                c[k * 100] = b'#';
                c
            })
            .collect();
        let refs: Vec<&[u8]> = chunks.iter().map(|c| c.as_slice()).collect();
        let pieces = pack_stream(9, &refs).expect("pack");
        let wants: Vec<usize> = chunks.iter().map(|c| c.len()).collect();
        let outs = unpack_stream(&pieces, &wants).expect("unpack");
        assert_eq!(outs, chunks);
        let stream: usize = pieces.iter().map(Vec::len).sum();
        let separate: usize = chunks.iter().map(|c| Codec::Zstd(9).compress(c).len()).sum();
        assert!(stream * 2 < separate, "문맥 {stream} vs 따로 {separate}");
        // 길이가 다르면 실패.
        let mut bad = wants.clone();
        bad[0] -= 1;
        assert!(unpack_stream(&pieces, &bad).is_none());
    }

    #[test]
    fn chunk_plan_matches_transfer_rules() {
        assert_eq!(plan_chunk_size(&text(1_000_000)), 128 * 1024);
        // 8 MiB 넘는 잘 줄어드는 파일 → 1 MiB
        assert_eq!(plan_chunk_size(&text(9 * 1024 * 1024)), 1024 * 1024);
        // 8 MiB 넘어도 안 줄어들면 기본 공식
        let n = noise(9 * 1024 * 1024);
        assert_eq!(plan_chunk_size(&n), chunk::chunk_size(n.len() as u64));
    }

    #[test]
    fn measure_reports_sane_numbers() {
        let chunks: Vec<Vec<u8>> = vec![text(200_000), noise(150_000), text(50_000)];
        for m in [Method::Lz4, Method::Zstd(3), Method::Brotli(5), Method::Xz(1), Method::ZstdStream(3)] {
            let r = measure(m, &chunks, 2);
            assert!(r.ok, "{}", m.label());
            assert_eq!(r.orig, 400_000);
            assert!(r.ratio() > 1.2, "{} {}", m.label(), r.ratio());
            assert!(r.comp_mbs > 0.0 && r.dec1_mbs > 0.0 && r.decn_mbs > 0.0);
            if !m.is_stream() {
                assert_eq!(r.raw_chunks, 1, "{} 무작위 청크는 원본", m.label());
            }
            assert!((r.recv_limit_mbps() - r.decn_mbs / r.ratio() * 8.0).abs() < 1e-9);
        }
    }

    #[test]
    fn groups_follow_folders() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("p2ps_test");
        for (sub, f) in [("1_code", "a.txt"), ("2_big", "b.txt"), ("2_big", "c.txt")] {
            fs::create_dir_all(root.join(sub)).unwrap();
            fs::write(root.join(sub).join(f), b"hello").unwrap();
        }
        fs::write(root.join("README.txt"), b"readme").unwrap();
        let (g, skipped) = collect_groups(std::slice::from_ref(&root)).unwrap();
        assert_eq!(g.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["1_code", "2_big"]);
        assert_eq!(g[1].files.len(), 2);
        assert_eq!(skipped, 1);
        // 하위 폴더가 없는 폴더는 그 자체가 한 묶음, 파일 인자는 모아서 한 묶음.
        let (g, _) = collect_groups(&[root.join("2_big"), root.join("README.txt")]).unwrap();
        assert_eq!(g.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["2_big", "파일 1개"]);
        assert!(collect_groups(&[root.join("없음")]).is_err());
    }

    #[test]
    fn best_for_line_picks_highest_ratio_that_keeps_up() {
        let row = |m, packed, decn| Row {
            method: m,
            orig: 1000,
            packed,
            raw_chunks: 0,
            comp_mbs: 1000.0,
            dec1_mbs: decn,
            decn_mbs: decn,
            ok: true,
        };
        let rows = vec![row(Method::Lz4, 500, 2000.0), row(Method::Zstd(19), 200, 1000.0), row(Method::Xz(6), 150, 20.0)];
        // xz 6: 20 MB/s ÷ 6.67배 × 8 ≈ 24 Mbps → 1 Mbps에선 xz, 100 Mbps는 못 따라감.
        assert_eq!(best_for_line(&rows, 1.0, Row::recv_limit_mbps).unwrap().method, Method::Xz(6));
        // zstd 19: 1000 ÷ 5 × 8 = 1600 Mbps
        assert_eq!(best_for_line(&rows, 100.0, Row::recv_limit_mbps).unwrap().method, Method::Zstd(19));
        assert_eq!(best_for_line(&rows, 5000.0, Row::recv_limit_mbps).unwrap().method, Method::Lz4);
        assert!(best_for_line(&rows, 1e9, Row::recv_limit_mbps).is_none());
        // 거의 안 줄어드는 방식(1.00배)은 고르지 않는다 → 원본.
        let flat = vec![row(Method::ZstdStream(19), 998, 5000.0)];
        assert!(best_for_line(&flat, 1.0, Row::recv_limit_mbps).is_none());
    }

    #[test]
    fn machine_info_is_filled() {
        let m = machine();
        assert!(m.cores >= 1);
        assert!(!m.cpu.is_empty() && !m.power.is_empty() && !m.os.is_empty());
        // Windows CI에서 레지스트리·전원 API가 실제로 읽히는지.
        #[cfg(windows)]
        {
            assert_ne!(m.cpu, "알 수 없음", "CPU 이름(레지스트리)");
            assert!(m.os.contains("Windows"), "{}", m.os);
            assert!(m.os.contains("빌드"), "{}", m.os);
        }
        eprintln!("{} · {} · {} · {}", m.cpu, m.cores, m.power, m.os);
    }

    #[test]
    fn widths_and_numbers() {
        assert_eq!(display_width("zstd 9 스트림 문맥"), 7 + 6 + 1 + 4);
        assert_eq!(speed(1234.4), "1,234");
        assert_eq!(speed(56.78), "56.8");
        assert_eq!(speed(3.456), "3.46");
        assert!(table_row(&Row {
            method: Method::Xz(6),
            orig: 100,
            packed: 10,
            raw_chunks: 2,
            comp_mbs: 5.0,
            dec1_mbs: 100.0,
            decn_mbs: 300.0,
            ok: true
        })
        .contains("xz 6 *"));
    }
}
