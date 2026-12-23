//! HDR formats that tell the screen about each picture: HDR10+ (SMPTE ST 2094-40) and Dolby Vision
//! profiles 8.1 (HEVC) and 10.1 (AV1). The picture itself stays HDR10, so a screen without them
//! shows it as before.

use std::time::Instant;

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::extension_metadata::blocks::{ExtMetadataBlock, ExtMetadataBlockLevel1, ExtMetadataBlockLevel6};
use dolby_vision::rpu::generate::GenerateConfig;
use dolby_vision::rpu::vdr_dm_data::CmVersion;

use super::VideoFormat;
use super::hdr_sei;
use super::light::{Light, nits_to_pq, pq_to_nits};
use crate::session::compositor::frame::HdrMetadata;

/// What a stream tells the screen about each picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DynamicHdr {
	Hdr10Plus,
	DolbyVision,
}

/// A change of the average signal from which the picture is a new scene.
const SCENE_CHANGE: f32 = 0.06;
/// How fast the values follow a change inside a scene, in seconds.
const SETTLE: f32 = 0.5;

/// The values the screen gets: the light of the pictures, without small jumps from picture to
/// picture, which would make the screen flicker.
#[derive(Clone, Debug, PartialEq)]
struct Scene {
	brightest: [f32; 3],
	darkest: f32,
	average: f32,
	average_nits: f32,
	percentiles: [f32; PERCENTILES.len()],
	/// The percentage of pixels of at most 100 nits.
	up_to_100_nits: f32,
}

impl Scene {
	fn of(light: &Light) -> Self {
		Self {
			brightest: light.brightest,
			darkest: light.darkest,
			average: light.average,
			average_nits: light.average_nits,
			percentiles: PERCENTILES.map(|(_, percent)| light.percentile(percent)),
			up_to_100_nits: light.percent_up_to(100.0),
		}
	}

	/// Go a `share` of the way to `next`. The peak rises at once: a screen that expects less than
	/// the picture has would clip it.
	fn follow(&mut self, next: &Self, share: f32) {
		let ease = |now: &mut f32, next: f32| *now += (next - *now) * share;
		for (now, next) in self.brightest.iter_mut().zip(next.brightest) {
			ease(now, next);
			*now = now.max(next);
		}
		ease(&mut self.darkest, next.darkest);
		self.darkest = self.darkest.min(next.darkest);
		ease(&mut self.average, next.average);
		ease(&mut self.average_nits, next.average_nits);
		for (now, next) in self.percentiles.iter_mut().zip(next.percentiles) {
			ease(now, next);
		}
		ease(&mut self.up_to_100_nits, next.up_to_100_nits);
	}

	fn peak(&self) -> f32 {
		self.brightest.into_iter().fold(0.0, f32::max)
	}
}

/// Writes the data of a stream's pictures.
pub(super) struct DynamicMetadata {
	kind: DynamicHdr,
	scene: Option<(Scene, Instant)>,
	failed: bool,
}

impl DynamicMetadata {
	pub fn new(kind: DynamicHdr) -> Self {
		Self {
			kind,
			scene: None,
			failed: false,
		}
	}

	/// Put the data for one picture in its encoded frame. `light` is the newest measurement, of
	/// this picture or the one before it; `None` before the first.
	pub fn add_to(
		&mut self,
		data: &mut Vec<u8>,
		format: VideoFormat,
		light: Option<&Light>,
		mastering: &HdrMetadata,
		now: Instant,
	) {
		let new_scene = light.is_some_and(|light| self.follow(Scene::of(light), now));
		let scene = self.scene.as_ref().map(|(scene, _)| scene);
		match self.kind {
			// Without a measurement there is nothing to say; the frame is HDR10.
			DynamicHdr::Hdr10Plus => {
				if let Some(scene) = scene {
					hdr_sei::insert_t35(data, &hdr10_plus(scene), format);
				}
			},
			// Dolby Vision needs its data in every frame.
			DynamicHdr::DolbyVision => match dolby_vision(scene, new_scene, mastering, format) {
				Ok(rpu) if format == VideoFormat::Av1 => hdr_sei::insert_t35(data, &rpu, format),
				Ok(rpu) => {
					data.extend_from_slice(&[0, 0, 0, 1]);
					data.extend_from_slice(&rpu);
				},
				Err(e) if !self.failed => {
					self.failed = true;
					tracing::warn!("Cannot write the Dolby Vision data of a frame: {e}");
				},
				Err(_) => {},
			},
		}
	}

	/// Take the values of a new picture. Returns whether it starts a scene.
	fn follow(&mut self, next: Scene, now: Instant) -> bool {
		match &mut self.scene {
			Some((scene, at)) if (scene.average - next.average).abs() < SCENE_CHANGE => {
				let passed = now.saturating_duration_since(*at).as_secs_f32();
				scene.follow(&next, 1.0 - (-passed / SETTLE).exp());
				*at = now;
				false
			},
			scene => {
				*scene = Some((next, now));
				true
			},
		}
	}
}

/// The entries of HDR10+'s distribution, with the percentile each one holds. Real metadata does
/// not follow the entries' own numbers: entry 5 holds the 99th percentile, entry 99 the 99.98th.
/// Entry 10 is no percentile at all, but the percentage of pixels of at most 100 nits.
const PERCENTILES: [(u8, f64); 9] = [
	(1, 1.0),
	(5, 99.0),
	(NITS_100_ENTRY, 10.0),
	(25, 25.0),
	(50, 50.0),
	(75, 75.0),
	(90, 90.0),
	(95, 95.0),
	(99, 99.98),
];
const NITS_100_ENTRY: u8 = 10;

/// `itu_t_t35` with HDR10+ data (ST 2094-40, application version 1), profile A: how bright the
/// picture is, and no tone curve.
fn hdr10_plus(scene: &Scene) -> Vec<u8> {
	// In 0.1 nits.
	let nits = |nits: f32| (nits * 10.0).round().clamp(0.0, 100_000.0) as u32;
	let level = |signal: f32| nits(pq_to_nits(signal));

	let mut bits = BitWriter::default();
	// Country (USA), provider and its code, application 4, version 1.
	for byte in [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01] {
		bits.put(byte, 8);
	}
	bits.put(1, 2); // One window: the whole picture.
	bits.put(0, 27); // No target display, as there is no tone curve.
	bits.put(0, 1); // No actual peak luminance of the target display.
	for channel in scene.brightest {
		bits.put(level(channel), 17);
	}
	bits.put(nits(scene.average_nits), 17);
	bits.put(PERCENTILES.len() as u32, 4);
	for ((entry, _), signal) in PERCENTILES.iter().zip(scene.percentiles) {
		bits.put(u32::from(*entry), 7);
		let value = match *entry {
			NITS_100_ENTRY => scene.up_to_100_nits.round() as u32,
			_ => level(signal.min(scene.peak())),
		};
		bits.put(value, 17);
	}
	bits.put(0, 10); // The fraction of bright pixels: not used.
	bits.put(0, 1); // No actual peak luminance of the mastering display.
	bits.put(0, 1); // No tone curve.
	bits.put(0, 1); // No colour saturation mapping.
	bits.bytes
}

/// The Dolby Vision data of a frame: an RPU NAL unit for HEVC, `itu_t_t35` for AV1.
fn dolby_vision(
	scene: Option<&Scene>,
	new_scene: bool,
	mastering: &HdrMetadata,
	format: VideoFormat,
) -> Result<Vec<u8>, String> {
	// In 12-bit PQ.
	let level = |signal: f32| (signal * 4095.0).round() as u16;
	let luminance = |tenth_millinits: u32| tenth_millinits as f32 / 10_000.0;
	let mastering_peak = nits_to_pq(luminance(mastering.max_luminance));
	let (darkest, peak, average) = match scene {
		Some(scene) => (scene.darkest, scene.peak(), scene.average),
		None => (0.0, mastering_peak, mastering_peak / 2.0),
	};
	let cm_version = CmVersion::V40;
	let config = GenerateConfig {
		cm_version,
		source_min_pq: Some(level(nits_to_pq(luminance(mastering.min_luminance)))),
		source_max_pq: Some(level(mastering_peak)),
		level6: Some(ExtMetadataBlockLevel6 {
			max_display_mastering_luminance: luminance(mastering.max_luminance).round() as u16,
			min_display_mastering_luminance: mastering.min_luminance.min(u32::from(u16::MAX)) as u16,
			max_content_light_level: mastering.max_cll,
			max_frame_average_light_level: mastering.max_fall,
		}),
		default_metadata_blocks: vec![ExtMetadataBlock::Level1(ExtMetadataBlockLevel1::from_stats_cm_version(
			level(darkest),
			level(peak),
			level(average),
			cm_version,
		))],
		..Default::default()
	};
	let mut rpu = DoviRpu::profile81_config(&config).map_err(|e| format!("{e:#}"))?;
	if let Some(data) = &mut rpu.vdr_dm_data {
		data.scene_refresh_flag = u64::from(new_scene);
	}
	match format {
		VideoFormat::Av1 => rpu.write_av1_rpu_metadata_obu_t35_complete(),
		_ => rpu.write_hevc_unspec62_nalu(),
	}
	.map_err(|e| format!("{e:#}"))
}

/// Writes fields of any number of bits, the highest bit first.
#[derive(Default)]
struct BitWriter {
	bytes: Vec<u8>,
	/// How many bits of the last byte are free.
	free: u32,
}

impl BitWriter {
	fn put(&mut self, value: u32, bits: u32) {
		for bit in (0..bits).rev() {
			if self.free == 0 {
				self.bytes.push(0);
				self.free = 8;
			}
			self.free -= 1;
			if let Some(last) = self.bytes.last_mut() {
				*last |= ((value >> bit & 1) as u8) << self.free;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Duration;

	/// A picture of 10 nits, with a tenth of it at `nits`.
	fn light(nits: f32) -> Light {
		let mut pixels = vec![[nits_to_pq(10.0); 3]; 90];
		pixels.extend([[nits_to_pq(nits), 0.0, 0.0]; 10]);
		Light::of(&pixels)
	}

	/// Read fields of the given widths.
	fn fields(bytes: &[u8], widths: &[u32]) -> Vec<u32> {
		let mut at = 0;
		let mut bit = || {
			let bit = bytes[at / 8] >> (7 - at % 8) & 1;
			at += 1;
			u32::from(bit)
		};
		(widths.iter())
			.map(|width| (0..*width).fold(0, |value, _| value << 1 | bit()))
			.collect()
	}

	#[test]
	fn hdr10_plus_tells_the_light() {
		let data = hdr10_plus(&Scene::of(&light(1000.0)));
		assert_eq!(data[..7], [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01]);
		let mut widths = vec![2, 27, 1, 17, 17, 17, 17, 4];
		widths.extend([7, 17].repeat(9));
		widths.extend([10, 1, 1, 1]);
		let fields = fields(&data[7..], &widths);
		assert_eq!(fields[..3], [1, 0, 0]);
		// In 0.1 nits.
		assert!(fields[3].abs_diff(10_000) < 10 && fields[4].abs_diff(100) < 3);
		assert!(fields[6].abs_diff(1090) < 20, "average {}", fields[6]);
		assert_eq!(fields[7], 9);
		let entry = |index: usize| (fields[8 + index * 2], fields[9 + index * 2]);
		assert!(entry(1).0 == 5 && entry(1).1.abs_diff(10_000) < 100);
		assert_eq!(entry(2), (10, 90));
		assert!(entry(4).0 == 50 && entry(4).1.abs_diff(100) < 3);
		assert!(entry(8).0 == 99 && entry(8).1.abs_diff(10_000) < 100);
		assert_eq!(fields[26..], [0, 0, 0, 0]);
		let bits: u32 = widths.iter().sum();
		assert_eq!(data.len(), 7 + (bits as usize).div_ceil(8));
	}

	#[test]
	fn dolby_vision_tells_the_light() {
		let scene = Scene::of(&light(1000.0));
		let mastering = HdrMetadata::fallback();
		let level_1 = |rpu: DoviRpu| {
			let data = rpu.vdr_dm_data.unwrap();
			assert_eq!(data.source_max_pq, 3079);
			match data.get_block(1) {
				Some(ExtMetadataBlock::Level1(level)) => (level.max_pq, data.scene_refresh_flag),
				block => panic!("{block:?}"),
			}
		};
		let hevc = dolby_vision(Some(&scene), true, &mastering, VideoFormat::Hevc).unwrap();
		assert_eq!(hevc[..3], [0x7C, 0x01, 0x19]);
		assert_eq!(level_1(DoviRpu::parse_unspec62_nalu(&hevc).unwrap()), (3079, 1));
		let av1 = dolby_vision(Some(&scene), false, &mastering, VideoFormat::Av1).unwrap();
		assert_eq!(av1[0], 0xB5);
		assert_eq!(
			level_1(DoviRpu::parse_itu_t35_dovi_metadata_obu(&av1).unwrap()),
			(3079, 0)
		);
	}

	#[test]
	fn the_data_is_in_the_frame() {
		let now = Instant::now();
		let mastering = HdrMetadata::fallback();
		// A parameter set, then a slice.
		let frame = [0, 0, 0, 1, 0x44, 0x01, 7, 0, 0, 0, 1, 0x02, 0x01, 9];
		let mut hdr10_plus = DynamicMetadata::new(DynamicHdr::Hdr10Plus);
		let mut data = frame.to_vec();
		hdr10_plus.add_to(&mut data, VideoFormat::Hevc, None, &mastering, now);
		assert_eq!(data, frame, "nothing is measured yet");
		hdr10_plus.add_to(&mut data, VideoFormat::Hevc, Some(&light(500.0)), &mastering, now);
		assert_eq!(data[..7], frame[..7]);
		assert_eq!(data[7..13], [0, 0, 0, 1, 0x4E, 0x01]);
		assert_eq!(data[data.len() - 7..], frame[7..]);

		let mut dolby_vision = DynamicMetadata::new(DynamicHdr::DolbyVision);
		let mut data = frame.to_vec();
		dolby_vision.add_to(&mut data, VideoFormat::Hevc, None, &mastering, now);
		assert_eq!(data[..frame.len()], frame);
		assert_eq!(data[frame.len()..][..6], [0, 0, 0, 1, 0x7C, 0x01]);
	}

	#[test]
	fn the_peak_rises_at_once_and_falls_slowly() {
		let mut stream = DynamicMetadata::new(DynamicHdr::Hdr10Plus);
		let start = Instant::now();
		let mut peak = |nits: f32, after: u64| {
			let new = stream.follow(Scene::of(&light(nits)), start + Duration::from_millis(after));
			(new, pq_to_nits(stream.scene.as_ref().unwrap().0.peak()).round())
		};
		assert_eq!(peak(400.0, 0), (true, 400.0));
		assert_eq!(peak(800.0, 16), (false, 800.0));
		let (new, falling) = peak(400.0, 32);
		assert!(!new && falling > 700.0 && falling < 800.0, "{falling}");
		assert!(peak(400.0, 10_000).1 < 401.0);
	}

	#[test]
	fn a_new_scene_does_not_wait() {
		let mut stream = DynamicMetadata::new(DynamicHdr::Hdr10Plus);
		let now = Instant::now();
		stream.follow(Scene::of(&Light::of(&[[nits_to_pq(500.0); 3]])), now);
		let dark = Scene::of(&Light::of(&[[nits_to_pq(1.0); 3]]));
		assert!(stream.follow(dark.clone(), now + Duration::from_millis(16)));
		assert_eq!(stream.scene.unwrap().0, dark);
	}
}
