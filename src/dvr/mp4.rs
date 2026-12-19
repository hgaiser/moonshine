//! A small MP4 writer for the DVR's clips: one video track (H.264, HEVC or AV1, as the encoder
//! wrote it) and an optional Opus track, the media data first and the index (`moov`) last.
//!
//! The writer takes each sample as it comes, so a recording goes to disk as it runs; the index
//! is written when it finishes. The codec's configuration comes from the first keyframe: H.264
//! and HEVC keep their parameter sets in the samples too (`avc3` and `hev1`), as the encoder
//! repeats them at every keyframe.
//!
//! A writer may keep a journal ([`Writer::journal_header`], [`Writer::take_journal`]): what the
//! index needs of each sample, as it is written. A file whose writer stopped before its index
//! (the host stopped unexpectedly) gets its index back from the journal ([`recover`]).

use std::io::{self, Seek, SeekFrom, Write};

/// The journal's first bytes.
const JOURNAL_MAGIC: &[u8; 8] = b"MSDVRJ1\0";
/// A journal record: the kind, the size, the duration and the delay.
const RECORD_BYTES: usize = 13;

/// The video's codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
	H264,
	Hevc,
	Av1,
}

/// The video track's time scale (ticks a second), as RTP's.
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// The audio track's time scale: Opus runs at 48 kHz.
pub const AUDIO_TIMESCALE: u32 = 48_000;

/// The Opus stream: its channels and, for more than two, its multistream layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusLayout {
	pub channels: u8,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: Vec<u8>,
}

/// A track's samples as written: where each one is, how big, how long, and which are keyframes.
#[derive(Default)]
struct Track {
	offsets: Vec<u64>,
	sizes: Vec<u32>,
	durations: Vec<u32>,
	sync: Vec<u32>,
	/// Ticks before the track's first sample, from the clip's start.
	delay: u64,
}

impl Track {
	fn duration(&self) -> u64 {
		self.durations.iter().map(|&duration| u64::from(duration)).sum()
	}
}

/// An MP4 file being written.
pub struct Writer<W: Write + Seek> {
	out: W,
	/// Where `mdat`'s 64-bit size goes.
	mdat_start: u64,
	position: u64,
	codec: Codec,
	width: u32,
	height: u32,
	/// The codec's configuration record, from the first keyframe.
	config: Vec<u8>,
	video: Track,
	audio: Option<(OpusLayout, Track)>,
	/// The journal's records not taken yet, when the writer keeps one.
	journal: Option<Vec<u8>>,
}

impl<W: Write + Seek> Writer<W> {
	/// Start a file. `keyframe` is the first sample: its parameter sets configure the track.
	pub fn new(
		mut out: W,
		codec: Codec,
		width: u32,
		height: u32,
		keyframe: &[u8],
		audio: Option<OpusLayout>,
	) -> io::Result<Self> {
		let config = match codec {
			Codec::H264 => avc_config(keyframe),
			Codec::Hevc => hevc_config(keyframe),
			Codec::Av1 => av1_config(keyframe),
		}
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "The keyframe has no codec configuration."))?;
		let brand = match codec {
			Codec::H264 => b"avc1",
			Codec::Hevc => b"hvc1",
			Codec::Av1 => b"av01",
		};
		let mut ftyp = Vec::new();
		ftyp.extend_from_slice(b"isom");
		ftyp.extend_from_slice(&512u32.to_be_bytes());
		for compatible in [b"isom", b"iso6", b"mp41", brand] {
			ftyp.extend_from_slice(compatible);
		}
		let ftyp = boxed(b"ftyp", &ftyp);
		out.write_all(&ftyp)?;
		// A large `mdat`: size 1, then the 64-bit size, filled in at the end.
		out.write_all(&1u32.to_be_bytes())?;
		out.write_all(b"mdat")?;
		out.write_all(&0u64.to_be_bytes())?;
		let mdat_start = ftyp.len() as u64;
		Ok(Self {
			out,
			mdat_start,
			position: mdat_start + 16,
			codec,
			width,
			height,
			config,
			video: Track::default(),
			audio: audio.map(|layout| (layout, Track::default())),
			journal: None,
		})
	}

	/// Keep a journal from now on: its header, which the records taken later follow.
	pub fn journal_header(&mut self) -> Vec<u8> {
		self.journal = Some(Vec::new());
		let mut out = JOURNAL_MAGIC.to_vec();
		out.push(match self.codec {
			Codec::H264 => 0,
			Codec::Hevc => 1,
			Codec::Av1 => 2,
		});
		out.extend_from_slice(&self.width.to_le_bytes());
		out.extend_from_slice(&self.height.to_le_bytes());
		out.extend_from_slice(&self.mdat_start.to_le_bytes());
		out.extend_from_slice(&(self.config.len() as u32).to_le_bytes());
		out.extend_from_slice(&self.config);
		match &self.audio {
			Some((layout, _)) => {
				out.extend_from_slice(&[1, layout.channels, layout.streams, layout.coupled_streams]);
				out.push(layout.mapping.len() as u8);
				out.extend_from_slice(&layout.mapping);
			},
			None => out.push(0),
		}
		out
	}

	/// The journal's records since the last call.
	pub fn take_journal(&mut self) -> Vec<u8> {
		self.journal.as_mut().map(std::mem::take).unwrap_or_default()
	}

	fn note(&mut self, kind: u8, size: u32, duration: u32, delay: u32) {
		if let Some(journal) = &mut self.journal {
			journal.push(kind);
			journal.extend_from_slice(&size.to_le_bytes());
			journal.extend_from_slice(&duration.to_le_bytes());
			journal.extend_from_slice(&delay.to_le_bytes());
		}
	}

	/// Write what is buffered to the file.
	pub fn flush(&mut self) -> io::Result<()> {
		self.out.flush()
	}

	/// Add a video sample (`duration` in [`VIDEO_TIMESCALE`] ticks), as the encoder wrote it.
	pub fn video(&mut self, data: &[u8], keyframe: bool, duration: u32) -> io::Result<()> {
		let sample = match self.codec {
			Codec::H264 | Codec::Hevc => length_prefixed(data),
			Codec::Av1 => without_temporal_delimiters(data),
		};
		if keyframe {
			self.video.sync.push(self.video.sizes.len() as u32 + 1);
		}
		self.video.offsets.push(self.position);
		self.video.sizes.push(sample.len() as u32);
		self.video.durations.push(duration.max(1));
		self.out.write_all(&sample)?;
		self.position += sample.len() as u64;
		self.note(u8::from(keyframe), sample.len() as u32, duration.max(1), 0);
		Ok(())
	}

	/// Add an Opus packet (`duration` in [`AUDIO_TIMESCALE`] ticks). `delay`: for the first, the
	/// ticks since the clip's start.
	pub fn audio(&mut self, packet: &[u8], duration: u32, delay: u64) -> io::Result<()> {
		let Some((_, track)) = &mut self.audio else {
			return Ok(());
		};
		let first = track.sizes.is_empty();
		if first {
			track.delay = delay;
		}
		track.offsets.push(self.position);
		track.sizes.push(packet.len() as u32);
		track.durations.push(duration.max(1));
		self.out.write_all(packet)?;
		self.position += packet.len() as u64;
		let delay = if first {
			u32::try_from(delay).unwrap_or(u32::MAX)
		} else {
			0
		};
		self.note(2, packet.len() as u32, duration.max(1), delay);
		Ok(())
	}

	/// The video's length so far, in [`VIDEO_TIMESCALE`] ticks.
	pub fn video_duration(&self) -> u64 {
		self.video.duration()
	}

	/// Write the index and finish the file: its size.
	pub fn finish(mut self) -> io::Result<u64> {
		let mdat_size = self.position - self.mdat_start;
		let moov = self.moov();
		self.out.write_all(&moov)?;
		let end = self.position + moov.len() as u64;
		self.out.seek(SeekFrom::Start(self.mdat_start + 8))?;
		self.out.write_all(&mdat_size.to_be_bytes())?;
		self.out.seek(SeekFrom::Start(end))?;
		self.out.flush()?;
		Ok(end)
	}

	fn moov(&self) -> Vec<u8> {
		// The movie's time scale is the video's.
		let video_duration = self.video.duration();
		let audio_duration = self.audio.as_ref().map_or(0, |(_, track)| {
			(track.delay + track.duration()) * u64::from(VIDEO_TIMESCALE) / u64::from(AUDIO_TIMESCALE)
		});
		let duration = video_duration.max(audio_duration);
		let next_track = if self.audio.is_some() { 3 } else { 2 };
		let mut moov = mvhd(duration, next_track);
		moov.extend(self.video_trak());
		if let Some((layout, track)) = &self.audio {
			moov.extend(audio_trak(layout, track));
		}
		boxed(b"moov", &moov)
	}

	fn video_trak(&self) -> Vec<u8> {
		let entry_name = match self.codec {
			Codec::H264 => b"avc3",
			Codec::Hevc => b"hev1",
			Codec::Av1 => b"av01",
		};
		let config_name = match self.codec {
			Codec::H264 => b"avcC",
			Codec::Hevc => b"hvcC",
			Codec::Av1 => b"av1C",
		};
		let mut entry = Vec::new();
		entry.extend_from_slice(&[0; 6]);
		entry.extend_from_slice(&1u16.to_be_bytes()); // data reference index
		entry.extend_from_slice(&[0; 16]);
		entry.extend_from_slice(&(self.width as u16).to_be_bytes());
		entry.extend_from_slice(&(self.height as u16).to_be_bytes());
		entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
		entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
		entry.extend_from_slice(&0u32.to_be_bytes());
		entry.extend_from_slice(&1u16.to_be_bytes()); // frame count
		entry.extend_from_slice(&[0; 32]); // compressor name
		entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
		entry.extend_from_slice(&(-1i16).to_be_bytes());
		entry.extend(boxed(config_name, &self.config));
		let stsd = sample_description(boxed(entry_name, &entry));
		let mut stbl = stsd;
		stbl.extend(stts(&self.video.durations));
		stbl.extend(full_box(b"stss", 0, &table(&self.video.sync)));
		stbl.extend(sample_tables(&self.video));
		let mut vmhd = Vec::new();
		vmhd.extend_from_slice(&[0; 8]);
		let mut minf = full_box(b"vmhd", 1, &vmhd);
		minf.extend(dinf());
		minf.extend(boxed(b"stbl", &stbl));
		let duration = self.video.duration();
		trak(
			1,
			duration,
			0,
			(self.width, self.height),
			b"vide",
			VIDEO_TIMESCALE,
			duration,
			&minf,
		)
	}
}

/// Finish `file`, whose writer kept `journal` but stopped before the index: the samples the
/// journal names that are whole in the file get an index, and what follows them is cut off.
/// Its size and its video's length in [`VIDEO_TIMESCALE`] ticks; an error for a journal that
/// cannot be read or names no whole video sample.
pub fn recover(file: std::fs::File, journal: &[u8]) -> io::Result<(u64, u64)> {
	let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
	let mut reader = Reader(journal);
	if reader.take(8) != Some(&JOURNAL_MAGIC[..]) {
		return Err(invalid("not a DVR journal"));
	}
	let codec = match reader.byte() {
		Some(0) => Codec::H264,
		Some(1) => Codec::Hevc,
		Some(2) => Codec::Av1,
		_ => return Err(invalid("unknown codec")),
	};
	let header = (|| {
		let width = reader.u32()?;
		let height = reader.u32()?;
		let mdat_start = u64::from_le_bytes(reader.take(8)?.try_into().ok()?);
		let config_len = reader.u32()? as usize;
		let config = reader.take(config_len)?.to_vec();
		let audio = match reader.byte()? {
			0 => None,
			_ => {
				let (channels, streams, coupled_streams) = (reader.byte()?, reader.byte()?, reader.byte()?);
				let mapping_len = usize::from(reader.byte()?);
				Some(OpusLayout {
					channels,
					streams,
					coupled_streams,
					mapping: reader.take(mapping_len)?.to_vec(),
				})
			},
		};
		Some((width, height, mdat_start, config, audio))
	})();
	let (width, height, mdat_start, config, audio) = header.ok_or_else(|| invalid("short journal header"))?;
	let length = file.metadata()?.len();
	let mut writer = Writer {
		out: io::BufWriter::new(file.try_clone()?),
		mdat_start,
		position: mdat_start + 16,
		codec,
		width,
		height,
		config,
		video: Track::default(),
		audio: audio.map(|layout| (layout, Track::default())),
		journal: None,
	};
	let (records, _) = reader.0.as_chunks::<RECORD_BYTES>();
	for record in records {
		let size = u32::from_le_bytes(record[1..5].try_into().expect("4 bytes"));
		let duration = u32::from_le_bytes(record[5..9].try_into().expect("4 bytes"));
		let delay = u32::from_le_bytes(record[9..13].try_into().expect("4 bytes"));
		if writer.position + u64::from(size) > length {
			break;
		}
		let track = match record[0] {
			0 | 1 => &mut writer.video,
			_ => match &mut writer.audio {
				Some((_, track)) => track,
				None => break,
			},
		};
		if record[0] == 1 {
			track.sync.push(track.sizes.len() as u32 + 1);
		}
		if record[0] == 2 && track.sizes.is_empty() {
			track.delay = u64::from(delay);
		}
		track.offsets.push(writer.position);
		track.sizes.push(size);
		track.durations.push(duration);
		writer.position += u64::from(size);
	}
	if writer.video.sizes.is_empty() {
		return Err(invalid("no whole video sample"));
	}
	file.set_len(writer.position)?;
	writer.out.seek(SeekFrom::Start(writer.position))?;
	let duration = writer.video.duration();
	let size = writer.finish()?;
	Ok((size, duration))
}

/// Reads a journal from its start.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
	fn take(&mut self, count: usize) -> Option<&'a [u8]> {
		let (head, rest) = self.0.split_at_checked(count)?;
		self.0 = rest;
		Some(head)
	}

	fn byte(&mut self) -> Option<u8> {
		self.take(1).map(|bytes| bytes[0])
	}

	fn u32(&mut self) -> Option<u32> {
		self.take(4)
			.map(|bytes| u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
	}
}

fn audio_trak(layout: &OpusLayout, track: &Track) -> Vec<u8> {
	let mut dops = vec![0, layout.channels];
	dops.extend_from_slice(&312u16.to_be_bytes()); // pre-skip
	dops.extend_from_slice(&AUDIO_TIMESCALE.to_be_bytes());
	dops.extend_from_slice(&0i16.to_be_bytes()); // gain
	if layout.channels <= 2 && layout.streams == 1 {
		dops.push(0);
	} else {
		dops.push(1);
		dops.push(layout.streams);
		dops.push(layout.coupled_streams);
		dops.extend_from_slice(&layout.mapping[..usize::from(layout.channels).min(layout.mapping.len())]);
	}
	let mut entry = Vec::new();
	entry.extend_from_slice(&[0; 6]);
	entry.extend_from_slice(&1u16.to_be_bytes());
	entry.extend_from_slice(&[0; 8]);
	entry.extend_from_slice(&u16::from(layout.channels).to_be_bytes());
	entry.extend_from_slice(&16u16.to_be_bytes()); // sample size
	entry.extend_from_slice(&[0; 4]);
	entry.extend_from_slice(&(AUDIO_TIMESCALE << 16).to_be_bytes());
	entry.extend(boxed(b"dOps", &dops));
	let mut stbl = sample_description(boxed(b"Opus", &entry));
	stbl.extend(stts(&track.durations));
	stbl.extend(sample_tables(track));
	let mut minf = full_box(b"smhd", 0, &[0; 4]);
	minf.extend(dinf());
	minf.extend(boxed(b"stbl", &stbl));
	let media = track.duration();
	let delay = track.delay * u64::from(VIDEO_TIMESCALE) / u64::from(AUDIO_TIMESCALE);
	let in_movie = media * u64::from(VIDEO_TIMESCALE) / u64::from(AUDIO_TIMESCALE);
	trak(2, in_movie, delay, (0, 0), b"soun", AUDIO_TIMESCALE, media, &minf)
}

fn boxed(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(body.len() + 8);
	out.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
	out.extend_from_slice(name);
	out.extend_from_slice(body);
	out
}

fn full_box(name: &[u8; 4], flags: u32, body: &[u8]) -> Vec<u8> {
	let mut full = (flags & 0x00FF_FFFF).to_be_bytes().to_vec();
	full.extend_from_slice(body);
	boxed(name, &full)
}

/// A version 1 full box (64-bit times).
fn full_box_v1(name: &[u8; 4], flags: u32, body: &[u8]) -> Vec<u8> {
	let mut full = ((1 << 24) | (flags & 0x00FF_FFFF)).to_be_bytes().to_vec();
	full.extend_from_slice(body);
	boxed(name, &full)
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn mvhd(duration: u64, next_track: u32) -> Vec<u8> {
	let mut body = Vec::new();
	body.extend_from_slice(&[0; 16]); // creation and modification times
	body.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
	body.extend_from_slice(&duration.to_be_bytes());
	body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate
	body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume
	body.extend_from_slice(&[0; 10]);
	for value in MATRIX {
		body.extend_from_slice(&value.to_be_bytes());
	}
	body.extend_from_slice(&[0; 24]);
	body.extend_from_slice(&next_track.to_be_bytes());
	full_box_v1(b"mvhd", 0, &body)
}

/// A track: `duration` and `delay` in the movie's time scale, the media's in `timescale`.
#[allow(clippy::too_many_arguments)]
fn trak(
	id: u32,
	duration: u64,
	delay: u64,
	(width, height): (u32, u32),
	handler: &[u8; 4],
	timescale: u32,
	media_duration: u64,
	minf: &[u8],
) -> Vec<u8> {
	let mut tkhd = Vec::new();
	tkhd.extend_from_slice(&[0; 16]);
	tkhd.extend_from_slice(&id.to_be_bytes());
	tkhd.extend_from_slice(&[0; 4]);
	tkhd.extend_from_slice(&(delay + duration).to_be_bytes());
	tkhd.extend_from_slice(&[0; 8]);
	tkhd.extend_from_slice(&0u16.to_be_bytes()); // layer
	tkhd.extend_from_slice(&0u16.to_be_bytes()); // alternate group
	let volume: u16 = if handler == b"soun" { 0x0100 } else { 0 };
	tkhd.extend_from_slice(&volume.to_be_bytes());
	tkhd.extend_from_slice(&[0; 2]);
	for value in MATRIX {
		tkhd.extend_from_slice(&value.to_be_bytes());
	}
	tkhd.extend_from_slice(&(width << 16).to_be_bytes());
	tkhd.extend_from_slice(&(height << 16).to_be_bytes());
	let mut trak = full_box_v1(b"tkhd", 3, &tkhd);
	// The edit list: an empty edit for the delay, then the whole media.
	let mut elst = Vec::new();
	let edits: Vec<(u64, i64)> = if delay > 0 {
		vec![(delay, -1), (duration, 0)]
	} else {
		vec![(duration, 0)]
	};
	elst.extend_from_slice(&(edits.len() as u32).to_be_bytes());
	for (segment, media_time) in edits {
		elst.extend_from_slice(&segment.to_be_bytes());
		elst.extend_from_slice(&media_time.to_be_bytes());
		elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
	}
	trak.extend(boxed(b"edts", &full_box_v1(b"elst", 0, &elst)));
	let mut mdhd = Vec::new();
	mdhd.extend_from_slice(&[0; 16]);
	mdhd.extend_from_slice(&timescale.to_be_bytes());
	mdhd.extend_from_slice(&media_duration.to_be_bytes());
	mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // language: und
	mdhd.extend_from_slice(&[0; 2]);
	let mut mdia = full_box_v1(b"mdhd", 0, &mdhd);
	let mut hdlr = vec![0; 4];
	hdlr.extend_from_slice(handler);
	hdlr.extend_from_slice(&[0; 12]);
	hdlr.extend_from_slice(b"Moonshine\0");
	mdia.extend(full_box(b"hdlr", 0, &hdlr));
	mdia.extend(boxed(b"minf", minf));
	trak.extend(boxed(b"mdia", &mdia));
	boxed(b"trak", &trak)
}

fn dinf() -> Vec<u8> {
	let mut dref = 1u32.to_be_bytes().to_vec();
	dref.extend(full_box(b"url ", 1, &[]));
	boxed(b"dinf", &full_box(b"dref", 0, &dref))
}

fn sample_description(entry: Vec<u8>) -> Vec<u8> {
	let mut stsd = 1u32.to_be_bytes().to_vec();
	stsd.extend(entry);
	full_box(b"stsd", 0, &stsd)
}

fn table(values: &[u32]) -> Vec<u8> {
	let mut out = (values.len() as u32).to_be_bytes().to_vec();
	for value in values {
		out.extend_from_slice(&value.to_be_bytes());
	}
	out
}

/// `stts`: runs of equal durations.
fn stts(durations: &[u32]) -> Vec<u8> {
	let mut runs: Vec<(u32, u32)> = Vec::new();
	for &duration in durations {
		match runs.last_mut() {
			Some((count, last)) if *last == duration => *count += 1,
			_ => runs.push((1, duration)),
		}
	}
	let mut body = (runs.len() as u32).to_be_bytes().to_vec();
	for (count, duration) in runs {
		body.extend_from_slice(&count.to_be_bytes());
		body.extend_from_slice(&duration.to_be_bytes());
	}
	full_box(b"stts", 0, &body)
}

/// `stsz`, `stsc` (a chunk per sample) and `co64`.
fn sample_tables(track: &Track) -> Vec<u8> {
	let mut stsz = 0u32.to_be_bytes().to_vec();
	stsz.extend(table(&track.sizes));
	let mut out = full_box(b"stsz", 0, &stsz);
	let mut stsc = 1u32.to_be_bytes().to_vec();
	for value in [1u32, 1, 1] {
		stsc.extend_from_slice(&value.to_be_bytes());
	}
	out.extend(full_box(b"stsc", 0, &stsc));
	let mut co64 = (track.offsets.len() as u32).to_be_bytes().to_vec();
	for offset in &track.offsets {
		co64.extend_from_slice(&offset.to_be_bytes());
	}
	out.extend(full_box(b"co64", 0, &co64));
	out
}

/// The NAL units of an Annex B stream, without their start codes.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
	let mut starts = Vec::new();
	let mut i = 0;
	while i + 3 <= data.len() {
		if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
			starts.push((i, i + 3));
			i += 3;
		} else {
			i += 1;
		}
	}
	let mut units = Vec::with_capacity(starts.len());
	for (n, &(_, payload)) in starts.iter().enumerate() {
		let mut end = starts.get(n + 1).map_or(data.len(), |&(code, _)| code);
		// A four-byte start code's leading zero, and trailing zeros, belong to no unit.
		while end > payload && data[end - 1] == 0 {
			end -= 1;
		}
		if end > payload {
			units.push(&data[payload..end]);
		}
	}
	units
}

/// Annex B as MP4 samples carry it: each unit after its 32-bit length.
fn length_prefixed(data: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(data.len() + 16);
	for unit in nal_units(data) {
		out.extend_from_slice(&(unit.len() as u32).to_be_bytes());
		out.extend_from_slice(unit);
	}
	out
}

/// A unit's payload without emulation prevention bytes.
fn rbsp(unit: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(unit.len());
	let mut zeros = 0;
	for &byte in unit {
		if zeros >= 2 && byte == 3 {
			zeros = 0;
			continue;
		}
		zeros = if byte == 0 { zeros + 1 } else { 0 };
		out.push(byte);
	}
	out
}

/// `avcC` from the first SPS and PPS.
fn avc_config(keyframe: &[u8]) -> Option<Vec<u8>> {
	let units = nal_units(keyframe);
	let sps = units.iter().find(|unit| unit[0] & 0x1F == 7)?;
	let pps = units.iter().find(|unit| unit[0] & 0x1F == 8)?;
	if sps.len() < 4 {
		return None;
	}
	let mut out = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
	out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
	out.extend_from_slice(sps);
	out.push(1);
	out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
	out.extend_from_slice(pps);
	Some(out)
}

/// Reads bits, most significant first.
struct Bits<'a> {
	data: &'a [u8],
	position: usize,
}

impl<'a> Bits<'a> {
	fn new(data: &'a [u8]) -> Self {
		Self { data, position: 0 }
	}

	fn bit(&mut self) -> Option<u32> {
		let byte = self.data.get(self.position / 8)?;
		let bit = (byte >> (7 - self.position % 8)) & 1;
		self.position += 1;
		Some(u32::from(bit))
	}

	fn bits(&mut self, count: u32) -> Option<u32> {
		(0..count).try_fold(0u32, |value, _| Some((value << 1) | self.bit()?))
	}

	/// An exponential-Golomb number.
	fn ue(&mut self) -> Option<u32> {
		let mut zeros = 0;
		while self.bit()? == 0 {
			zeros += 1;
			if zeros > 31 {
				return None;
			}
		}
		Some((1u32 << zeros) - 1 + self.bits(zeros)?)
	}

	/// AV1's variable length number.
	fn uvlc(&mut self) -> Option<u32> {
		let mut zeros = 0;
		while self.bit()? == 0 {
			zeros += 1;
			if zeros >= 32 {
				return None;
			}
		}
		Some(self.bits(zeros)? + ((1u32 << zeros) - 1))
	}
}

/// `hvcC` from the first VPS, SPS and PPS.
fn hevc_config(keyframe: &[u8]) -> Option<Vec<u8>> {
	let units = nal_units(keyframe);
	let kind = |unit: &&[u8]| (unit[0] >> 1) & 0x3F;
	let vps = units.iter().find(|unit| kind(unit) == 32)?;
	let sps = units.iter().find(|unit| kind(unit) == 33)?;
	let pps = units.iter().find(|unit| kind(unit) == 34)?;
	let payload = rbsp(sps.get(2..)?);
	// The SPS starts with a byte of ids, then the general profile, tier and level: 12 bytes.
	let ptl = payload.get(1..13)?;
	let max_sub_layers = (payload[0] >> 1) & 0x07;
	let mut bits = Bits::new(&payload);
	bits.position = 8 + 96;
	// The sub-layers' profiles, when there are any.
	if max_sub_layers > 0 {
		let mut flags = Vec::new();
		for _ in 0..max_sub_layers {
			flags.push((bits.bit()?, bits.bit()?));
		}
		for _ in max_sub_layers..8 {
			bits.bits(2)?;
		}
		for (profile, level) in flags {
			if profile == 1 {
				bits.bits(88)?;
			}
			if level == 1 {
				bits.bits(8)?;
			}
		}
	}
	bits.ue()?; // sps id
	let chroma_format = bits.ue()?;
	if chroma_format == 3 {
		bits.bit()?;
	}
	bits.ue()?; // width
	bits.ue()?; // height
	if bits.bit()? == 1 {
		for _ in 0..4 {
			bits.ue()?;
		}
	}
	let depth_luma = bits.ue()?;
	let depth_chroma = bits.ue()?;
	let mut out = vec![1];
	out.extend_from_slice(ptl);
	out.extend_from_slice(&0xF000u16.to_be_bytes()); // min spatial segmentation
	out.push(0xFC); // parallelism
	out.push(0xFC | (chroma_format as u8 & 0x03));
	out.push(0xF8 | (depth_luma as u8 & 0x07));
	out.push(0xF8 | (depth_chroma as u8 & 0x07));
	out.extend_from_slice(&0u16.to_be_bytes()); // average frame rate
	// Constant frame rate 0, temporal layers, nested, 4-byte lengths.
	out.push(((max_sub_layers + 1) << 3) | (1 << 2) | 3);
	out.push(3);
	for (nal_type, unit) in [(32u8, vps), (33, sps), (34, pps)] {
		out.push(0x80 | nal_type);
		out.extend_from_slice(&1u16.to_be_bytes());
		out.extend_from_slice(&(unit.len() as u16).to_be_bytes());
		out.extend_from_slice(unit);
	}
	Some(out)
}

/// The OBUs of an AV1 sample: (type, the whole OBU).
fn obus(data: &[u8]) -> Vec<(u8, &[u8])> {
	let mut out = Vec::new();
	let mut at = 0;
	while at < data.len() {
		let header = data[at];
		let kind = (header >> 3) & 0x0F;
		let extension = header & 0x04 != 0;
		let has_size = header & 0x02 != 0;
		let mut payload = at + 1 + usize::from(extension);
		let size = if has_size {
			let mut size = 0usize;
			let mut shift = 0;
			loop {
				let Some(&byte) = data.get(payload) else {
					return out;
				};
				payload += 1;
				size |= usize::from(byte & 0x7F) << shift;
				shift += 7;
				if byte & 0x80 == 0 || shift > 56 {
					break;
				}
			}
			size
		} else {
			data.len().saturating_sub(payload)
		};
		let end = (payload + size).min(data.len());
		out.push((kind, &data[at..end]));
		at = end;
	}
	out
}

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;

fn without_temporal_delimiters(data: &[u8]) -> Vec<u8> {
	obus(data)
		.into_iter()
		.filter(|(kind, _)| *kind != OBU_TEMPORAL_DELIMITER)
		.flat_map(|(_, obu)| obu.iter().copied())
		.collect()
}

/// `av1C` from the sequence header.
fn av1_config(keyframe: &[u8]) -> Option<Vec<u8>> {
	let (_, obu) = obus(keyframe)
		.into_iter()
		.find(|(kind, _)| *kind == OBU_SEQUENCE_HEADER)?;
	// The payload, after the header and its size.
	let mut payload = 1 + usize::from(obu[0] & 0x04 != 0);
	if obu[0] & 0x02 != 0 {
		while obu.get(payload)? & 0x80 != 0 {
			payload += 1;
		}
		payload += 1;
	}
	let mut b = Bits::new(obu.get(payload..)?);
	let profile = b.bits(3)?;
	b.bit()?; // still picture
	let reduced = b.bit()? == 1;
	let (level, tier);
	if reduced {
		level = b.bits(5)?;
		tier = 0;
	} else {
		let mut decoder_model = false;
		let mut delay_length = 0;
		if b.bit()? == 1 {
			// Timing info.
			b.bits(32)?;
			b.bits(32)?;
			if b.bit()? == 1 {
				b.uvlc()?;
			}
			decoder_model = b.bit()? == 1;
			if decoder_model {
				delay_length = b.bits(5)? + 1;
				b.bits(32)?;
				b.bits(5)?;
				b.bits(5)?;
			}
		}
		let display_delay = b.bit()? == 1;
		let operating_points = b.bits(5)? + 1;
		let mut first = None;
		for _ in 0..operating_points {
			b.bits(12)?;
			let level = b.bits(5)?;
			let tier = if level > 7 { b.bit()? } else { 0 };
			first.get_or_insert((level, tier));
			if decoder_model && b.bit()? == 1 {
				b.bits(delay_length)?;
				b.bits(delay_length)?;
				b.bit()?;
			}
			if display_delay && b.bit()? == 1 {
				b.bits(4)?;
			}
		}
		(level, tier) = first?;
	}
	let width_bits = b.bits(4)? + 1;
	let height_bits = b.bits(4)? + 1;
	b.bits(width_bits)?;
	b.bits(height_bits)?;
	if !reduced && b.bit()? == 1 {
		b.bits(4)?;
		b.bits(3)?;
	}
	b.bits(3)?; // 128x128 superblocks, filter intra, intra edge filter
	if !reduced {
		b.bits(4)?; // inter-intra, masked compound, warped motion, dual filter
		let order_hint = b.bit()? == 1;
		if order_hint {
			b.bits(2)?;
		}
		let screen_content = if b.bit()? == 1 { 2 } else { b.bit()? };
		if screen_content > 0 && b.bit()? == 0 {
			b.bit()?;
		}
		if order_hint {
			b.bits(3)?;
		}
	}
	b.bits(3)?; // superres, cdef, restoration
	// The colour configuration.
	let high_bitdepth = b.bit()?;
	let twelve_bit = if profile == 2 && high_bitdepth == 1 {
		b.bit()?
	} else {
		0
	};
	let monochrome = if profile == 1 { 0 } else { b.bit()? };
	let (mut primaries, mut transfer, mut matrix) = (2, 2, 2);
	if b.bit()? == 1 {
		primaries = b.bits(8)?;
		transfer = b.bits(8)?;
		matrix = b.bits(8)?;
	}
	let (subsampling_x, subsampling_y, mut position) = if monochrome == 1 {
		(1, 1, 0)
	} else if primaries == 1 && transfer == 13 && matrix == 0 {
		(0, 0, 0)
	} else {
		b.bit()?; // colour range
		let (x, y) = match profile {
			0 => (1, 1),
			1 => (0, 0),
			_ if twelve_bit == 1 => {
				let x = b.bit()?;
				(x, if x == 1 { b.bit()? } else { 0 })
			},
			_ => (1, 0),
		};
		(x, y, 0)
	};
	if monochrome == 0 && subsampling_x == 1 && subsampling_y == 1 && !(primaries == 1 && transfer == 13 && matrix == 0)
	{
		position = b.bits(2)?;
	}
	let mut out = vec![
		0x81,
		((profile as u8) << 5) | (level as u8 & 0x1F),
		((tier as u8) << 7)
			| ((high_bitdepth as u8) << 6)
			| ((twelve_bit as u8) << 5)
			| ((monochrome as u8) << 4)
			| ((subsampling_x as u8) << 3)
			| ((subsampling_y as u8) << 2)
			| (position as u8 & 0x03),
		0,
	];
	out.extend_from_slice(obu);
	Some(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An H.264 keyframe: SPS (High, level 4.1), PPS and a slice.
	const H264_KEY: &[u8] = &[
		0, 0, 0, 1, 0x67, 0x64, 0x00, 0x29, 0xAC, 0x2B, 0x40, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0, 0, 1, 0x65, 0x88,
		0x84, 0x00, 0x00, 0x03, 0x00, 0x10,
	];

	#[test]
	fn annex_b_becomes_length_prefixed() {
		let units = nal_units(H264_KEY);
		assert_eq!(units.len(), 3);
		assert_eq!(units[0][0], 0x67);
		assert_eq!(units[2], &[0x65, 0x88, 0x84, 0x00, 0x00, 0x03, 0x00, 0x10]);
		let sample = length_prefixed(H264_KEY);
		assert_eq!(&sample[..4], &7u32.to_be_bytes());
		assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3]), vec![0, 0, 1, 0, 0]);
		let config = avc_config(H264_KEY).unwrap();
		assert_eq!(&config[..6], &[1, 0x64, 0x00, 0x29, 0xFF, 0xE1]);
	}

	#[test]
	fn hevc_takes_its_profile_from_the_sps() {
		// VPS, SPS (Main, level 4, 1920x1080, 8 bit, 4:2:0) and PPS.
		let mut key = vec![0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01];
		key.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01]);
		let mut sps = vec![0x01]; // vps 0, one layer, nested
		sps.extend_from_slice(&[0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x78]);
		// sps id 0 (1), chroma 1 (010), width 1920, height 1080, no window, depths 0 and 0.
		let mut writer = BitWriter::default();
		writer.ue(0);
		writer.ue(1);
		writer.ue(1920);
		writer.ue(1080);
		writer.bit(0);
		writer.ue(0);
		writer.ue(0);
		sps.extend(writer.finish());
		key.extend(sps);
		key.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1]);
		let config = hevc_config(&key).unwrap();
		assert_eq!(config[0], 1);
		assert_eq!(config[1], 0x01); // Main
		assert_eq!(config[12], 0x78); // level 4
		assert_eq!(config[16], 0xFD); // 4:2:0
		assert_eq!((config[17], config[18]), (0xF8, 0xF8)); // 8 bit
		assert_eq!(config[22], 3); // three arrays
	}

	#[derive(Default)]
	struct BitWriter {
		bits: Vec<u8>,
	}

	impl BitWriter {
		fn bit(&mut self, bit: u8) {
			self.bits.push(bit);
		}

		fn bits(&mut self, value: u32, count: u32) {
			for shift in (0..count).rev() {
				self.bit(((value >> shift) & 1) as u8);
			}
		}

		fn ue(&mut self, value: u32) {
			let coded = value + 1;
			let length = 32 - coded.leading_zeros();
			self.bits(0, length - 1);
			self.bits(coded, length);
		}

		fn finish(mut self) -> Vec<u8> {
			self.bit(1);
			while !self.bits.len().is_multiple_of(8) {
				self.bit(0);
			}
			self.bits
				.chunks(8)
				.map(|byte| byte.iter().fold(0, |value, bit| (value << 1) | bit))
				.collect()
		}
	}

	#[test]
	fn av1_reads_its_sequence_header() {
		// Main profile, reduced still picture header off, no timing, one operating point at
		// level 8 (4.0), 1920x1080, 8 bit 4:2:0.
		let mut w = BitWriter::default();
		w.bits(0, 3); // profile
		w.bit(0); // still
		w.bit(0); // reduced
		w.bit(0); // timing info
		w.bit(0); // display delay
		w.bits(0, 5); // one operating point
		w.bits(0, 12);
		w.bits(8, 5); // level 8
		w.bit(0); // tier
		w.bits(10, 4); // width bits 11
		w.bits(10, 4);
		w.bits(1919, 11);
		w.bits(1079, 11);
		w.bit(0); // frame ids
		w.bits(0, 3);
		w.bits(0, 4);
		w.bit(1); // order hint
		w.bits(0, 2);
		w.bit(1); // choose screen content tools
		w.bit(1); // choose integer mv
		w.bits(6, 3); // order hint bits
		w.bits(0, 3);
		w.bit(0); // high bitdepth
		w.bit(0); // mono
		w.bit(0); // colour description
		w.bit(0); // range
		w.bits(0, 2); // sample position
		w.bit(0); // film grain
		let payload = w.finish();
		let mut key = vec![0x12, 0x00]; // temporal delimiter with size 0
		key.push(0x0A); // sequence header with size
		key.push(payload.len() as u8);
		key.extend_from_slice(&payload);
		key.extend_from_slice(&[0x32, 0x01, 0xAA]); // frame OBU
		let config = av1_config(&key).unwrap();
		assert_eq!(&config[..4], &[0x81, 0x08, 0x0C, 0]);
		assert_eq!(without_temporal_delimiters(&key).len(), key.len() - 2);
	}

	#[test]
	fn a_file_has_its_tracks_and_index() {
		let mut out = std::io::Cursor::new(Vec::new());
		let layout = OpusLayout {
			channels: 2,
			streams: 1,
			coupled_streams: 1,
			mapping: vec![0, 1],
		};
		let mut writer = Writer::new(&mut out, Codec::H264, 1280, 720, H264_KEY, Some(layout)).unwrap();
		writer.video(H264_KEY, true, 1500).unwrap();
		writer.video(&[0, 0, 1, 0x41, 0x9A], false, 1500).unwrap();
		writer.audio(&[0xFC, 1, 2], 480, 960).unwrap();
		assert_eq!(writer.video_duration(), 3000);
		let size = writer.finish().unwrap();
		let data = out.into_inner();
		assert_eq!(size, data.len() as u64);
		assert_eq!(&data[4..8], b"ftyp");
		let find = |name: &[u8]| data.windows(4).any(|window| window == name);
		for name in [
			b"mdat", b"moov", b"avc3", b"avcC", b"Opus", b"dOps", b"stss", b"co64", b"elst",
		] {
			assert!(find(name), "{}", String::from_utf8_lossy(name));
		}
	}

	#[test]
	fn a_file_without_its_index_is_recovered_from_its_journal() {
		let folder = tempfile::tempdir().unwrap();
		let path = folder.path().join("rec.mp4");
		let layout = OpusLayout {
			channels: 2,
			streams: 1,
			coupled_streams: 1,
			mapping: vec![0, 1],
		};
		let file = std::fs::File::create(&path).unwrap();
		let mut writer = Writer::new(io::BufWriter::new(file), Codec::H264, 1280, 720, H264_KEY, Some(layout)).unwrap();
		let mut journal = writer.journal_header();
		writer.video(H264_KEY, true, 1500).unwrap();
		writer.audio(&[0xFC, 1, 2], 480, 960).unwrap();
		writer.video(&[0, 0, 1, 0x41, 0x9A], false, 1500).unwrap();
		journal.extend(writer.take_journal());
		writer.flush().unwrap();
		// The host stops: the last sample is half written, and there is no index.
		drop(writer);
		let whole = std::fs::metadata(&path).unwrap().len();
		{
			use std::io::Write as _;
			let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
			file.write_all(&[0, 0, 0, 9, 0x41]).unwrap();
		}
		journal.extend([0u8, 9, 0, 0, 0, 220, 5, 0, 0, 0, 0, 0, 0]);

		let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
		let (size, duration) = recover(file, &journal).unwrap();
		let data = std::fs::read(&path).unwrap();
		assert_eq!(size, data.len() as u64);
		assert_eq!(duration, 3000);
		assert!(size > whole);
		// The cut sample is gone; the index follows the whole ones.
		assert_eq!(&data[whole as usize + 4..whole as usize + 8], b"moov");
		let mdat_size = u64::from_be_bytes(data[40..48].try_into().unwrap());
		assert_eq!(mdat_size, whole - 32);
		let find = |name: &[u8]| data.windows(4).any(|window| window == name);
		for name in [b"avcC", b"dOps", b"stss", b"elst"] {
			assert!(find(name), "{}", String::from_utf8_lossy(name));
		}
		// A journal of another kind is refused.
		let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
		assert!(recover(file, b"nonsense").is_err());
	}
}
