//! H.265 without a decoder: RTP (RFC 7798) to Annex-B, and the headers the
//! graphics card needs read out for it (`dxva`). Main profile only, which is
//! all this client asks the host for.

use std::collections::HashMap;

use anyhow::{bail, ensure, Context, Result};

use crate::h264::{DepacketizeError, FuState, NalTypes, START_CODE};

pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_AP: u8 = 48;
pub const NAL_FU: u8 = 49;

pub fn nal_type(first_byte: u8) -> u8 {
    first_byte >> 1 & 0x3F
}

/// A picture decoding can start at.
pub fn is_irap(nal_type: u8) -> bool {
    (16..=23).contains(&nal_type)
}

pub fn is_idr(nal_type: u8) -> bool {
    matches!(nal_type, 19 | 20)
}

/// Whether a payload begins with a parameter set (alone, or first in an
/// aggregation packet), as every key frame does.
pub fn starts_with_parameters(payload: &[u8]) -> bool {
    let first = match payload.first().map(|b| nal_type(*b)) {
        Some(NAL_AP) => payload.get(4).map(|b| nal_type(*b)),
        t => t,
    };
    matches!(first, Some(NAL_VPS | NAL_SPS))
}

/// [`crate::h264::depacketize`] for H.265.
pub fn depacketize(payload: &[u8], fu: &mut FuState, out: &mut Vec<u8>) -> Result<NalTypes, DepacketizeError> {
    let mut types = NalTypes::default();
    if payload.len() < 2 {
        return Err(DepacketizeError::Empty);
    }
    match nal_type(payload[0]) {
        NAL_AP => {
            fu.reset();
            let mut rest = &payload[2..];
            while !rest.is_empty() {
                let size = rest.get(..2).map(|s| u16::from_be_bytes([s[0], s[1]]) as usize).ok_or(DepacketizeError::Truncated("AP"))?;
                let nal = rest.get(2..2 + size).ok_or(DepacketizeError::Truncated("AP"))?;
                if let Some(first) = nal.first() {
                    out.extend_from_slice(&START_CODE);
                    out.extend_from_slice(nal);
                    types.push(nal_type(*first));
                }
                rest = &rest[2 + size..];
            }
        }
        NAL_FU => {
            let header = *payload.get(2).ok_or(DepacketizeError::Truncated("FU"))?;
            let inner = header & 0x3F;
            if header & 0x80 != 0 {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(&[payload[0] & 0x81 | inner << 1, payload[1]]);
                types.push(inner);
                fu.in_fragment = true;
            } else if !fu.in_fragment {
                return Err(DepacketizeError::FuWithoutStart);
            }
            out.extend_from_slice(&payload[3..]);
            if header & 0x40 != 0 {
                fu.in_fragment = false;
            }
        }
        t @ 0..=47 => {
            fu.reset();
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(payload);
            types.push(t);
        }
        t => return Err(DepacketizeError::Unsupported(t)),
    }
    Ok(types)
}

/// The NAL units of an Annex-B access unit, without their start codes.
pub fn nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &s)| {
            let mut end = starts.get(n + 1).map_or(data.len(), |e| e - 3);
            // A NAL unit never ends in zeros: they belong to the next start code.
            while end > s && data[end - 1] == 0 {
                end -= 1;
            }
            &data[s..end]
        })
        .filter(|n| n.len() > 2)
        .collect()
}

/// Reads a NAL unit's payload bit by bit.
struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    /// Leaves out the 2 header bytes and the emulation prevention bytes.
    fn new(nal: &[u8]) -> Self {
        let mut data = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &b in nal.get(2..).unwrap_or_default() {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Bits { data, at: 0 }
    }

    fn u(&mut self, n: u32) -> Result<u32> {
        let mut v = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.at / 8).context("the header is cut off")?;
            v = v << 1 | (byte >> (7 - self.at % 8) & 1) as u32;
            self.at += 1;
        }
        Ok(v)
    }

    fn flag(&mut self) -> Result<bool> {
        Ok(self.u(1)? == 1)
    }

    fn skip(&mut self, n: usize) {
        self.at += n;
    }

    fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            ensure!(zeros < 32, "bad number in the header");
        }
        Ok(((1u64 << zeros) - 1) as u32 + self.u(zeros)?)
    }

    /// `ue` with the largest value the standard allows.
    fn ue_max(&mut self, max: u32) -> Result<u32> {
        let v = self.ue()?;
        ensure!(v <= max, "a header value of {v} where {max} is the most");
        Ok(v)
    }

    fn se(&mut self) -> Result<i32> {
        let v = self.ue()? as i64;
        Ok(if v & 1 == 1 { (v + 1) / 2 } else { -v / 2 } as i32)
    }
}

/// A reference picture set: (POC difference, used by this very picture).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Rps {
    pub before: Vec<(i32, bool)>,
    pub after: Vec<(i32, bool)>,
    /// Pictures in the set this one was predicted from (0: written out).
    pub predicted_from: usize,
}

impl Rps {
    /// `sets` are the ones before it. A slice's own set says which of the
    /// SPS's it is predicted from; within the SPS it is always the last.
    fn parse(b: &mut Bits, sets: &[Rps], in_slice: bool) -> Result<Rps> {
        let mut out = Rps::default();
        if !sets.is_empty() && b.flag()? {
            let back = if in_slice { b.ue_max(sets.len() as u32 - 1)? as usize + 1 } else { 1 };
            let from = &sets[sets.len() - back];
            let negative = b.flag()?;
            let delta = b.ue_max(0x7FFF)? as i32 + 1;
            let delta = if negative { -delta } else { delta };
            out.predicted_from = from.before.len() + from.after.len();
            // Every picture of the other set, and that set's own picture.
            for d in from.before.iter().chain(&from.after).map(|p| p.0).chain([0]) {
                let used = b.flag()?;
                let kept = used || b.flag()?;
                let d = d + delta;
                if kept && d != 0 {
                    if d < 0 { &mut out.before } else { &mut out.after }.push((d, used));
                }
            }
            out.before.sort_by_key(|p| -p.0);
            out.after.sort_by_key(|p| p.0);
        } else {
            let (before, after) = (b.ue_max(16)?, b.ue_max(16)?);
            for (count, sign, list) in [(before, -1, &mut out.before), (after, 1, &mut out.after)] {
                let mut d = 0;
                for _ in 0..count {
                    d += sign * (b.ue_max(0x7FFF)? as i32 + 1);
                    list.push((d, b.flag()?));
                }
            }
        }
        ensure!(out.before.len() + out.after.len() <= 16, "too many reference pictures");
        Ok(out)
    }
}

#[derive(Debug, Default, Clone)]
pub struct Sps {
    pub width: u32,
    pub height: u32,
    /// The part to show: x, y, width, height.
    pub visible: (u32, u32, u32, u32),
    pub log2_max_poc_lsb: u32,
    pub max_dec_pic_buffering: u32,
    pub log2_min_cb: u32,
    pub log2_diff_cb: u32,
    pub log2_min_tb: u32,
    pub log2_diff_tb: u32,
    pub depth_inter: u32,
    pub depth_intra: u32,
    pub amp: bool,
    pub sao: bool,
    pub pcm: bool,
    /// The next four as the header writes them (less 1, less 1, less 3).
    pub pcm_bits_luma: u32,
    pub pcm_bits_chroma: u32,
    pub log2_min_pcm: u32,
    pub log2_diff_pcm: u32,
    pub pcm_no_loop_filter: bool,
    pub sets: Vec<Rps>,
    pub long_term: bool,
    /// (POC's low bits, used by the picture)
    pub long_term_pics: Vec<(u32, bool)>,
    pub temporal_mvp: bool,
    pub strong_intra: bool,
}

impl Sps {
    fn parse(nal: &[u8]) -> Result<(u32, Sps)> {
        let mut s = Sps::default();
        let b = &mut Bits::new(nal);
        b.skip(4);
        let layers = b.u(3)?;
        b.skip(1);
        // profile_tier_level
        b.skip(88 + 8);
        let present = (0..layers).map(|_| Ok((b.flag()?, b.flag()?))).collect::<Result<Vec<_>>>()?;
        if layers > 0 {
            b.skip(2 * (8 - layers as usize));
        }
        for (profile, level) in present {
            b.skip(if profile { 88 } else { 0 } + if level { 8 } else { 0 });
        }
        let id = b.ue_max(15)?;
        ensure!(b.ue()? == 1, "only 4:2:0 video can be decoded");
        s.width = b.ue_max(16384)?;
        s.height = b.ue_max(16384)?;
        ensure!(s.width > 0 && s.height > 0, "an empty picture");
        s.visible = (0, 0, s.width, s.height);
        if b.flag()? {
            let (l, r, t, bottom) = (b.ue_max(8192)? * 2, b.ue_max(8192)? * 2, b.ue_max(8192)? * 2, b.ue_max(8192)? * 2);
            ensure!(l + r < s.width && t + bottom < s.height, "nothing of the picture is visible");
            s.visible = (l, t, s.width - l - r, s.height - t - bottom);
        }
        ensure!(b.ue()? == 0 && b.ue()? == 0, "only 8-bit video can be decoded");
        s.log2_max_poc_lsb = b.ue_max(12)? + 4;
        for _ in if b.flag()? { 0 } else { layers }..=layers {
            s.max_dec_pic_buffering = b.ue_max(15)? + 1;
            b.ue()?;
            b.ue()?;
        }
        s.log2_min_cb = b.ue_max(3)? + 3;
        s.log2_diff_cb = b.ue_max(3)?;
        s.log2_min_tb = b.ue_max(3)? + 2;
        s.log2_diff_tb = b.ue_max(3)?;
        s.depth_inter = b.ue_max(4)?;
        s.depth_intra = b.ue_max(4)?;
        ensure!(!b.flag()?, "scaling lists aren't supported");
        s.amp = b.flag()?;
        s.sao = b.flag()?;
        s.pcm = b.flag()?;
        if s.pcm {
            s.pcm_bits_luma = b.u(4)?;
            s.pcm_bits_chroma = b.u(4)?;
            s.log2_min_pcm = b.ue_max(2)?;
            s.log2_diff_pcm = b.ue_max(2)?;
            s.pcm_no_loop_filter = b.flag()?;
        }
        for _ in 0..b.ue_max(64)? {
            let set = Rps::parse(b, &s.sets, false)?;
            s.sets.push(set);
        }
        s.long_term = b.flag()?;
        if s.long_term {
            for _ in 0..b.ue_max(32)? {
                let pic = (b.u(s.log2_max_poc_lsb)?, b.flag()?);
                s.long_term_pics.push(pic);
            }
        }
        s.temporal_mvp = b.flag()?;
        s.strong_intra = b.flag()?;
        // What follows (colours, timing) the decoder doesn't need.
        Ok((id, s))
    }
}

#[derive(Debug, Default, Clone)]
pub struct Pps {
    pub sps: u32,
    pub dependent_slices: bool,
    pub output_flag: bool,
    pub extra_slice_bits: u32,
    pub sign_hiding: bool,
    pub cabac_init: bool,
    /// Less one, as written.
    pub refs_l0: u32,
    pub refs_l1: u32,
    /// Less 26, as written.
    pub init_qp: i32,
    pub constrained_intra: bool,
    pub transform_skip: bool,
    pub cu_qp_delta: bool,
    pub cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub slice_chroma_qp: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles: bool,
    pub entropy_sync: bool,
    /// Tile columns and rows, less one; and the written sizes, less one.
    pub columns: u32,
    pub rows: u32,
    pub column_widths: Vec<u32>,
    pub row_heights: Vec<u32>,
    pub uniform_tiles: bool,
    pub filter_across_tiles: bool,
    pub filter_across_slices: bool,
    pub deblocking_override: bool,
    pub deblocking_off: bool,
    pub beta_offset: i32,
    pub tc_offset: i32,
    pub lists_modification: bool,
    /// Less two, as written.
    pub log2_merge_level: u32,
    pub slice_extension: bool,
}

impl Pps {
    fn parse(nal: &[u8]) -> Result<(u32, Pps)> {
        let b = &mut Bits::new(nal);
        let id = b.ue_max(63)?;
        let mut p = Pps { sps: b.ue_max(15)?, dependent_slices: b.flag()?, output_flag: b.flag()?, ..Default::default() };
        p.extra_slice_bits = b.u(3)?;
        p.sign_hiding = b.flag()?;
        p.cabac_init = b.flag()?;
        p.refs_l0 = b.ue_max(14)?;
        p.refs_l1 = b.ue_max(14)?;
        p.init_qp = b.se()?;
        p.constrained_intra = b.flag()?;
        p.transform_skip = b.flag()?;
        p.cu_qp_delta = b.flag()?;
        if p.cu_qp_delta {
            p.cu_qp_delta_depth = b.ue_max(3)?;
        }
        p.cb_qp_offset = b.se()?;
        p.cr_qp_offset = b.se()?;
        p.slice_chroma_qp = b.flag()?;
        p.weighted_pred = b.flag()?;
        p.weighted_bipred = b.flag()?;
        p.transquant_bypass = b.flag()?;
        p.tiles = b.flag()?;
        p.entropy_sync = b.flag()?;
        if p.tiles {
            p.columns = b.ue_max(19)?;
            p.rows = b.ue_max(21)?;
            p.uniform_tiles = b.flag()?;
            if !p.uniform_tiles {
                for (count, list) in [(p.columns, &mut p.column_widths), (p.rows, &mut p.row_heights)] {
                    for _ in 0..count {
                        list.push(b.ue_max(0xFFFF)?);
                    }
                }
            }
            p.filter_across_tiles = b.flag()?;
        }
        p.filter_across_slices = b.flag()?;
        if b.flag()? {
            p.deblocking_override = b.flag()?;
            p.deblocking_off = b.flag()?;
            if !p.deblocking_off {
                p.beta_offset = b.se()?;
                p.tc_offset = b.se()?;
            }
        }
        ensure!(!b.flag()?, "scaling lists aren't supported");
        p.lists_modification = b.flag()?;
        p.log2_merge_level = b.ue_max(4)?;
        p.slice_extension = b.flag()?;
        Ok((id, p))
    }
}

/// What the first slice of a picture says about it.
#[derive(Debug, Default)]
pub struct Slice {
    pub nal_type: u8,
    pub temporal_id: u8,
    pub pps: u32,
    pub poc_lsb: u32,
    pub rps: Rps,
    /// The set is written in the slice itself, in this many bits.
    pub rps_bits: Option<usize>,
    pub long_term: Vec<LongTerm>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LongTerm {
    /// The POC's low bits.
    pub lsb: u32,
    /// How many times those wrapped since, when they aren't enough.
    pub wraps: Option<u32>,
    pub used: bool,
}

/// The parameter sets seen so far.
#[derive(Default)]
pub struct Parameters {
    sps: HashMap<u32, Sps>,
    pps: HashMap<u32, Pps>,
}

impl Parameters {
    /// Remembers `nal` if it is a parameter set.
    pub fn read(&mut self, nal: &[u8]) -> Result<()> {
        match nal_type(nal[0]) {
            NAL_SPS => {
                let (id, s) = Sps::parse(nal).context("SPS")?;
                self.sps.insert(id, s);
            }
            NAL_PPS => {
                let (id, p) = Pps::parse(nal).context("PPS")?;
                self.pps.insert(id, p);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn of(&self, slice: &Slice) -> Result<(&Sps, &Pps)> {
        let pps = self.pps.get(&slice.pps).context("no PPS yet")?;
        Ok((self.sps.get(&pps.sps).context("no SPS yet")?, pps))
    }

    /// Reads a picture's first slice up to its reference pictures.
    pub fn slice(&self, nal: &[u8]) -> Result<Slice> {
        let mut s = Slice { nal_type: nal_type(nal[0]), temporal_id: (nal[1] & 7).saturating_sub(1), ..Default::default() };
        // The header fits in far less; the rest of the slice is picture data.
        let b = &mut Bits::new(&nal[..nal.len().min(1024)]);
        ensure!(b.flag()?, "the picture's first slice is missing");
        if is_irap(s.nal_type) {
            b.skip(1);
        }
        s.pps = b.ue_max(63)?;
        let (sps, pps) = self.of(&s)?;
        b.skip(pps.extra_slice_bits as usize);
        b.ue()?; // slice_type
        if pps.output_flag {
            b.skip(1);
        }
        if is_idr(s.nal_type) {
            return Ok(s);
        }
        s.poc_lsb = b.u(sps.log2_max_poc_lsb)?;
        if b.flag()? {
            let index = b.u(bits_for(sps.sets.len()))? as usize;
            s.rps = sps.sets.get(index).context("no such reference picture set")?.clone();
        } else {
            let from = b.at;
            s.rps = Rps::parse(b, &sps.sets, true)?;
            s.rps_bits = Some(b.at - from);
        }
        if sps.long_term {
            let from_sps = if sps.long_term_pics.is_empty() { 0 } else { b.ue_max(32)? };
            let written = b.ue_max(32)?;
            let mut wraps = 0u32;
            for i in 0..from_sps + written {
                let (lsb, used) = if i < from_sps {
                    let index = b.u(bits_for(sps.long_term_pics.len()))? as usize;
                    *sps.long_term_pics.get(index).context("no such long-term picture")?
                } else {
                    (b.u(sps.log2_max_poc_lsb)?, b.flag()?)
                };
                // Counted on from the one before, within each kind.
                if i == from_sps {
                    wraps = 0;
                }
                let needed = b.flag()?;
                if needed {
                    wraps = b.ue()?.checked_add(wraps).context("bad long-term picture")?;
                }
                s.long_term.push(LongTerm { lsb, wraps: needed.then_some(wraps), used });
            }
        }
        Ok(s)
    }
}

/// Bits that number `count` things.
fn bits_for(count: usize) -> u32 {
    count.max(1).next_power_of_two().trailing_zeros()
}

/// Counts pictures the way the host does (their POC).
#[derive(Default)]
pub struct PictureOrder {
    /// The last one that others count from.
    previous: i32,
}

impl PictureOrder {
    /// `restart`: decoding starts at this picture.
    pub fn next(&mut self, slice: &Slice, log2_max_lsb: u32, restart: bool) -> i32 {
        let (max, lsb) = (1i32 << log2_max_lsb, slice.poc_lsb as i32);
        let poc = if is_idr(slice.nal_type) {
            0
        } else if restart {
            lsb
        } else {
            let (before, msb) = (self.previous & (max - 1), self.previous & !(max - 1));
            if lsb < before && before - lsb >= max / 2 {
                msb.wrapping_add(max) + lsb
            } else if lsb > before && lsb - before > max / 2 {
                msb.wrapping_sub(max) + lsb
            } else {
                msb + lsb
            }
        };
        // Leading pictures and ones nothing refers to don't count.
        let leading = (6..=9).contains(&slice.nal_type);
        let unreferenced = slice.nal_type <= 14 && slice.nal_type % 2 == 0;
        if slice.temporal_id == 0 && !leading && !unreferenced {
            self.previous = poc;
        }
        poc
    }
}

/// A decoded picture kept for others to refer to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Kept {
    pub surface: usize,
    pub poc: i32,
    pub long_term: bool,
}

/// Which kept pictures the next one uses, as indices into the kept ones.
#[derive(Debug, Default, PartialEq)]
pub struct References {
    pub before: Vec<u8>,
    pub after: Vec<u8>,
    pub long_term: Vec<u8>,
}

/// Forgets the pictures `slice` no longer lists and finds the ones it uses.
pub fn references(kept: &mut Vec<Kept>, slice: &Slice, poc: i32, log2_max_lsb: u32) -> Result<References> {
    let mask = (1i32 << log2_max_lsb) - 1;
    // For each kept picture: whether it stays, and as a long-term one.
    let mut keep: Vec<Option<bool>> = vec![None; kept.len()];
    let (mut before, mut after, mut long) = (Vec::new(), Vec::new(), Vec::new());
    for l in &slice.long_term {
        let found = kept.iter().position(|k| match l.wraps {
            None => k.poc & mask == l.lsb as i32,
            Some(w) => k.poc as i64 == (poc & !mask) as i64 - ((w as i64) << log2_max_lsb) + l.lsb as i64,
        });
        match found {
            Some(i) => {
                keep[i] = Some(true);
                if l.used {
                    long.push(i);
                }
            }
            None if l.used => bail!("a long-term picture is missing"),
            None => {}
        }
    }
    for (list, wanted) in [(&slice.rps.before, &mut before), (&slice.rps.after, &mut after)] {
        for (delta, used) in list {
            match kept.iter().position(|k| !k.long_term && k.poc == poc + delta) {
                Some(i) => {
                    keep[i].get_or_insert(false);
                    if *used {
                        wanted.push(i);
                    }
                }
                None if *used => bail!("the picture at {delta} from this one is missing"),
                None => {}
            }
        }
    }
    ensure!(before.len() <= 8 && after.len() <= 8 && long.len() <= 8, "too many reference pictures");
    // Where each picture is once the others are gone.
    let index = |list: Vec<usize>| list.iter().map(|&i| keep[..i].iter().flatten().count() as u8).collect();
    let found = References { before: index(before), after: index(after), long_term: index(long) };
    let mut state = keep.iter();
    kept.retain_mut(|k| match state.next().copied().flatten() {
        Some(long_term) => {
            k.long_term = long_term;
            true
        }
        None => false,
    });
    ensure!(kept.len() <= 15, "too many pictures kept");
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes headers for the tests.
    #[derive(Default)]
    struct Writer(Vec<bool>);
    impl Writer {
        fn u(&mut self, n: u32, v: u32) -> &mut Self {
            (0..n).rev().for_each(|i| self.0.push(v >> i & 1 == 1));
            self
        }
        fn ue(&mut self, v: u32) -> &mut Self {
            let len = 32 - (v + 1).leading_zeros();
            self.u(len - 1, 0).u(len, v + 1)
        }
        fn bits(&self) -> Bits {
            let data = self.0.chunks(8).map(|c| c.iter().enumerate().fold(0, |b, (i, v)| b | (*v as u8) << (7 - i))).collect();
            Bits { data, at: 0 }
        }
    }

    #[test]
    fn numbers() {
        let mut w = Writer::default();
        w.ue(0).ue(1).ue(7).ue(255).ue(3).ue(4).u(5, 17);
        let mut b = w.bits();
        assert_eq!([b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap()], [0, 1, 7, 255]);
        assert_eq!([b.se().unwrap(), b.se().unwrap()], [2, -2]);
        assert_eq!(b.u(5).unwrap(), 17);
        assert!(b.u(16).is_err(), "past the end");
        assert_eq!([bits_for(0), bits_for(1), bits_for(2), bits_for(3), bits_for(4), bits_for(5)], [0, 0, 1, 2, 2, 3]);
    }

    #[test]
    fn splits_nal_units_and_drops_emulation_bytes() {
        let data = [0, 0, 0, 1, 0x40, 1, 5, 0, 0, 1, 0x42, 1, 0, 0, 3, 1, 9, 0, 0, 0, 1, 0x26, 1, 7];
        let n = nals(&data);
        assert_eq!(n, [&[0x40, 1, 5][..], &[0x42, 1, 0, 0, 3, 1, 9], &[0x26, 1, 7]]);
        assert_eq!(Bits::new(n[1]).data, [0, 0, 1, 9]);
        assert_eq!([nal_type(0x40), nal_type(0x42), nal_type(0x26)], [NAL_VPS, NAL_SPS, 19]);
    }

    #[test]
    fn reference_sets_written_and_predicted() {
        // -1, -3 | +2, written out.
        let mut w = Writer::default();
        w.ue(2).ue(1).ue(0).u(1, 1).ue(1).u(1, 0).ue(1).u(1, 1);
        let first = Rps::parse(&mut w.bits(), &[], false).unwrap();
        assert_eq!(first, Rps { before: vec![(-1, true), (-3, false)], after: vec![(2, true)], predicted_from: 0 });
        // In a slice, from that one a picture on: -2, not -4, +1, and -1.
        let mut w = Writer::default();
        w.u(1, 1).ue(0).u(1, 1).ue(0);
        w.u(1, 1).u(2, 0).u(1, 1).u(1, 1);
        let next = Rps::parse(&mut w.bits(), &[first], true).unwrap();
        assert_eq!(next, Rps { before: vec![(-1, true), (-2, true)], after: vec![(1, true)], predicted_from: 3 });
    }

    #[test]
    fn counts_pictures_across_the_wrap() {
        let mut order = PictureOrder::default();
        let slice = |nal_type, poc_lsb| Slice { nal_type, poc_lsb, ..Default::default() };
        assert_eq!(order.next(&slice(19, 0), 4, true), 0);
        for n in 1..100 {
            assert_eq!(order.next(&slice(1, n % 16), 4, false), n as i32);
        }
        assert_eq!(order.next(&slice(20, 0), 4, true), 0);
    }

    #[test]
    fn keeps_what_is_listed_and_notices_what_is_missing() {
        let kept = |poc, surface| Kept { surface, poc, long_term: false };
        let mut dpb = vec![kept(7, 3), kept(8, 0), kept(9, 1)];
        let slice = Slice { rps: Rps { before: vec![(-1, true), (-3, false)], ..Default::default() }, ..Default::default() };
        let r = references(&mut dpb, &slice, 10, 8).unwrap();
        assert_eq!(dpb, [kept(7, 3), kept(9, 1)]);
        assert_eq!(r, References { before: vec![1], ..Default::default() });
        assert!(references(&mut dpb, &slice, 12, 8).is_err());
        // A long-term one by its low bits.
        let slice = Slice { long_term: vec![LongTerm { lsb: 7, wraps: None, used: true }], ..Default::default() };
        let r = references(&mut dpb, &slice, 300, 8).unwrap();
        assert_eq!(dpb, [Kept { surface: 3, poc: 7, long_term: true }]);
        assert_eq!(r.long_term, [0]);
    }

    #[test]
    fn rtp_payloads() {
        let (mut fu, mut out) = (FuState::default(), Vec::new());
        // VPS and SPS together, then a key frame slice in two pieces.
        let ap = [NAL_AP << 1, 1, 0, 3, 0x40, 1, 9, 0, 3, 0x42, 1, 8];
        assert!(starts_with_parameters(&ap));
        let t = depacketize(&ap, &mut fu, &mut out).unwrap();
        assert!(t.contains(NAL_VPS) && t.contains(NAL_SPS) && !t.contains(0) && !t.contains(1));
        let t = depacketize(&[NAL_FU << 1, 1, 0x80 | 19, 5, 6], &mut fu, &mut out).unwrap();
        assert!(t.contains(19));
        depacketize(&[NAL_FU << 1, 1, 0x40 | 19, 7], &mut fu, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x40, 1, 9, 0, 0, 0, 1, 0x42, 1, 8, 0, 0, 0, 1, 0x26, 1, 5, 6, 7]);
        assert_eq!(depacketize(&[NAL_FU << 1, 1, 19, 7], &mut fu, &mut out), Err(DepacketizeError::FuWithoutStart));
    }
}
