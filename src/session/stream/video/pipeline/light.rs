//! How bright each picture is, for the HDR formats that tell the screen (`hdr_dynamic.rs`).
//!
//! [`LightMeter`] runs a compute shader (`light.comp`) over the captured picture, after the encoder
//! has read it and before its buffer goes back to the compositor. The encode is already queued
//! then, so the measurement does not delay the picture.

use ash::vk;
use pixelforge::VideoContext;

const SHADER: &[u8] = include_bytes!("light.spv");

/// The histogram's bins, over the PQ signal. As in the shader.
const BINS: usize = 1024;
/// The brightest value of each channel, then the histogram.
const RESULT_WORDS: usize = 3 + BINS;
const PUSH_CONSTANTS_SIZE: u32 = 16;
/// The pixels that one shader group covers in each direction.
const GROUP_PIXELS: u32 = 32;

/// What the pixels of a picture are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LightSource {
	/// SDR.
	Srgb,
	/// BT.709 primaries, linear, 1.0 is 80 nits.
	Scrgb,
	/// BT.2020 and PQ.
	Pq,
}

impl LightSource {
	/// The shader's number for it, and the luminance of 1.0. The luminances are pixelforge's.
	fn parameters(self) -> (u32, f32) {
		match self {
			Self::Srgb => (0, 203.0),
			Self::Scrgb => (1, 80.0),
			Self::Pq => (2, 0.0),
		}
	}
}

/// The light of one picture. Every value is a PQ signal (0 to 1) in BT.2020.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Light {
	/// The brightest red, green and blue.
	pub brightest: [f32; 3],
	/// The darkest and the average of each pixel's brightest channel.
	pub darkest: f32,
	pub average: f32,
	/// The average of each pixel's brightest channel, in nits.
	pub average_nits: f32,
	/// How many pixels have their brightest channel in each step of the signal.
	histogram: Vec<u32>,
	pixels: u64,
}

impl Light {
	/// From the shader's result. `None` for a picture without pixels.
	fn from_result(result: &[u32]) -> Option<Self> {
		let (brightest, histogram) = result.split_at_checked(3)?;
		let pixels: u64 = histogram.iter().map(|count| u64::from(*count)).sum();
		if pixels == 0 {
			return None;
		}
		let mean = |value: &dyn Fn(usize) -> f64| {
			let sum: f64 = (histogram.iter().enumerate())
				.map(|(bin, count)| f64::from(*count) * value(bin))
				.sum();
			(sum / pixels as f64) as f32
		};
		Some(Self {
			brightest: [0, 1, 2].map(|channel| brightest[channel] as f32 / 65535.0),
			darkest: bin_signal(histogram.iter().position(|count| *count > 0).unwrap_or(0)),
			average: mean(&|bin| f64::from(bin_signal(bin))),
			average_nits: mean(&|bin| f64::from(pq_to_nits(bin_signal(bin)))),
			histogram: histogram.to_vec(),
			pixels,
		})
	}

	/// The brightest channel of the brightest pixel.
	pub fn peak(&self) -> f32 {
		self.brightest.into_iter().fold(0.0, f32::max)
	}

	/// The signal that `percent` of the pixels do not exceed.
	pub fn percentile(&self, percent: f64) -> f32 {
		let wanted = (self.pixels as f64 * percent / 100.0).ceil().max(1.0) as u64;
		let mut seen = 0;
		for (bin, count) in self.histogram.iter().enumerate() {
			seen += u64::from(*count);
			if seen >= wanted {
				return bin_signal(bin).min(self.peak());
			}
		}
		self.peak()
	}

	/// The percentage of pixels of at most `nits`.
	pub fn percent_up_to(&self, nits: f32) -> f32 {
		let last = ((nits_to_pq(nits) * BINS as f32) as usize).min(BINS - 1);
		let pixels: u64 = self.histogram[..=last].iter().map(|count| u64::from(*count)).sum();
		(pixels as f64 * 100.0 / self.pixels as f64) as f32
	}

	/// The light of a picture made of `pixels`, as RGB signals.
	#[cfg(test)]
	pub fn of(pixels: &[[f32; 3]]) -> Self {
		let mut result = vec![0u32; RESULT_WORDS];
		for pixel in pixels {
			for (channel, value) in pixel.iter().enumerate() {
				result[channel] = result[channel].max((value * 65535.0).round() as u32);
			}
			let value = pixel.iter().copied().fold(0.0, f32::max);
			result[3 + ((value * BINS as f32) as usize).min(BINS - 1)] += 1;
		}
		Self::from_result(&result).unwrap()
	}
}

/// The signal in the middle of a bin; black for the first.
fn bin_signal(bin: usize) -> f32 {
	match bin {
		0 => 0.0,
		bin => (bin as f32 + 0.5) / BINS as f32,
	}
}

const M1: f32 = 0.159_301_76;
const M2: f32 = 78.84375;
const C1: f32 = 0.8359375;
const C2: f32 = 18.851_563;
const C3: f32 = 18.6875;

/// The luminance of a PQ signal (SMPTE ST 2084).
pub(super) fn pq_to_nits(signal: f32) -> f32 {
	let power = signal.clamp(0.0, 1.0).powf(1.0 / M2);
	10_000.0 * ((power - C1).max(0.0) / (C2 - C3 * power)).powf(1.0 / M1)
}

/// The PQ signal of a luminance.
pub(super) fn nits_to_pq(nits: f32) -> f32 {
	let power = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
	((C1 + C2 * power) / (1.0 + C3 * power)).powf(M2)
}

/// Measures pictures on the encoder's device.
pub(super) struct LightMeter {
	context: VideoContext,
	push_descriptor: ash::khr::push_descriptor::Device,
	set_layout: vk::DescriptorSetLayout,
	layout: vk::PipelineLayout,
	pipeline: vk::Pipeline,
	sampler: vk::Sampler,
	pool: vk::CommandPool,
	commands: vk::CommandBuffer,
	fence: vk::Fence,
	buffer: vk::Buffer,
	memory: vk::DeviceMemory,
	/// The buffer's memory, as the CPU sees it.
	result: *mut u32,
}

// SAFETY: `result` points into `memory`, which the meter owns, and only `&mut self` uses it.
unsafe impl Send for LightMeter {}

impl LightMeter {
	pub fn new(context: VideoContext) -> Result<Self, String> {
		if !context.has_push_descriptor() {
			return Err("the driver has no push descriptors".into());
		}
		let mut meter = Self {
			push_descriptor: ash::khr::push_descriptor::Device::load(context.instance(), context.device()),
			context,
			set_layout: vk::DescriptorSetLayout::null(),
			layout: vk::PipelineLayout::null(),
			pipeline: vk::Pipeline::null(),
			sampler: vk::Sampler::null(),
			pool: vk::CommandPool::null(),
			commands: vk::CommandBuffer::null(),
			fence: vk::Fence::null(),
			buffer: vk::Buffer::null(),
			memory: vk::DeviceMemory::null(),
			result: std::ptr::null_mut(),
		};
		// What was made before an error goes with the meter: Vulkan ignores null handles.
		meter.create().map_err(|e| format!("Vulkan: {e}"))?;
		Ok(meter)
	}

	fn create(&mut self) -> Result<(), vk::Result> {
		let device = self.context.device();
		let binding = |binding, kind| {
			vk::DescriptorSetLayoutBinding::default()
				.binding(binding)
				.descriptor_type(kind)
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE)
		};
		let bindings = [
			binding(0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
			binding(1, vk::DescriptorType::STORAGE_BUFFER),
		];
		let push_constants = [vk::PushConstantRange::default()
			.stage_flags(vk::ShaderStageFlags::COMPUTE)
			.size(PUSH_CONSTANTS_SIZE)];
		let code = ash::util::read_spv(&mut std::io::Cursor::new(SHADER))
			.map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
		// SAFETY: the create infos and what they point to live through the calls, the handles are
		// this device's, and the buffer's memory stays mapped until it is freed.
		unsafe {
			self.set_layout = device.create_descriptor_set_layout(
				&vk::DescriptorSetLayoutCreateInfo::default()
					.flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
					.bindings(&bindings),
				None,
			)?;
			self.layout = device.create_pipeline_layout(
				&vk::PipelineLayoutCreateInfo::default()
					.set_layouts(&[self.set_layout])
					.push_constant_ranges(&push_constants),
				None,
			)?;
			let module = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
			let stage = vk::PipelineShaderStageCreateInfo::default()
				.stage(vk::ShaderStageFlags::COMPUTE)
				.module(module)
				.name(c"main");
			let pipelines = device.create_compute_pipelines(
				vk::PipelineCache::null(),
				&[vk::ComputePipelineCreateInfo::default()
					.stage(stage)
					.layout(self.layout)],
				None,
			);
			device.destroy_shader_module(module, None);
			self.pipeline = pipelines.map_err(|(_, e)| e)?[0];
			self.sampler = device.create_sampler(
				&vk::SamplerCreateInfo::default()
					.address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
					.address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
				None,
			)?;
			self.pool = device.create_command_pool(
				&vk::CommandPoolCreateInfo::default()
					.flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
					.queue_family_index(self.context.compute_queue_family()),
				None,
			)?;
			self.commands = device.allocate_command_buffers(
				&vk::CommandBufferAllocateInfo::default()
					.command_pool(self.pool)
					.command_buffer_count(1),
			)?[0];
			self.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
			let size = (RESULT_WORDS * size_of::<u32>()) as u64;
			self.buffer = device.create_buffer(
				&vk::BufferCreateInfo::default()
					.size(size)
					.usage(vk::BufferUsageFlags::STORAGE_BUFFER),
				None,
			)?;
			let needs = device.get_buffer_memory_requirements(self.buffer);
			let shared = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
			let memory_type = (self.context)
				.find_memory_type(needs.memory_type_bits, shared | vk::MemoryPropertyFlags::HOST_CACHED)
				.or_else(|| self.context.find_memory_type(needs.memory_type_bits, shared))
				.ok_or(vk::Result::ERROR_OUT_OF_HOST_MEMORY)?;
			self.memory = device.allocate_memory(
				&vk::MemoryAllocateInfo::default()
					.allocation_size(needs.size)
					.memory_type_index(memory_type),
				None,
			)?;
			device.bind_buffer_memory(self.buffer, self.memory, 0)?;
			self.result = (device.map_memory(self.memory, 0, size, vk::MemoryMapFlags::empty())?).cast();
		}
		Ok(())
	}

	/// Measure `image`, a DMA-BUF of the compositor that the encoder has read and released, and
	/// wait for the result.
	pub fn measure(
		&mut self,
		image: vk::Image,
		format: vk::Format,
		size: (u32, u32),
		source: LightSource,
	) -> Result<Option<Light>, vk::Result> {
		let view_info = vk::ImageViewCreateInfo::default()
			.image(image)
			.view_type(vk::ImageViewType::TYPE_2D)
			.format(format)
			.subresource_range(COLOR);
		// SAFETY: the caller keeps the image alive through the call, and the call ends after the GPU
		// is done with the view, the commands and the buffer.
		unsafe {
			let view = self.context.device().create_image_view(&view_info, None)?;
			let done = self.run(image, view, size, source);
			let device = self.context.device();
			device.destroy_image_view(view, None);
			done?;
			Ok(Light::from_result(std::slice::from_raw_parts(
				self.result,
				RESULT_WORDS,
			)))
		}
	}

	/// # Safety
	///
	/// `view` is a view of `image`, and the encoder has released the image.
	unsafe fn run(
		&mut self,
		image: vk::Image,
		view: vk::ImageView,
		(width, height): (u32, u32),
		source: LightSource,
	) -> Result<(), vk::Result> {
		let device = self.context.device();
		let commands = self.commands;
		let family = self.context.compute_queue_family();
		// The encoder takes the image from the foreign queue family and gives it back in GENERAL.
		// So does the meter.
		let handover = |from, to, before, after| {
			vk::ImageMemoryBarrier::default()
				.image(image)
				.subresource_range(COLOR)
				.old_layout(vk::ImageLayout::GENERAL)
				.new_layout(vk::ImageLayout::GENERAL)
				.src_queue_family_index(from)
				.dst_queue_family_index(to)
				.src_access_mask(before)
				.dst_access_mask(after)
		};
		let foreign = vk::QUEUE_FAMILY_FOREIGN_EXT;
		let acquire = handover(foreign, family, vk::AccessFlags::empty(), vk::AccessFlags::SHADER_READ);
		let release = handover(family, foreign, vk::AccessFlags::empty(), vk::AccessFlags::empty());
		let to_cpu = vk::MemoryBarrier::default()
			.src_access_mask(vk::AccessFlags::SHADER_WRITE)
			.dst_access_mask(vk::AccessFlags::HOST_READ);
		let sampled = [vk::DescriptorImageInfo::default()
			.sampler(self.sampler)
			.image_view(view)
			.image_layout(vk::ImageLayout::GENERAL)];
		let written = [vk::DescriptorBufferInfo::default()
			.buffer(self.buffer)
			.range(vk::WHOLE_SIZE)];
		let descriptors = [
			vk::WriteDescriptorSet::default()
				.dst_binding(0)
				.descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
				.image_info(&sampled),
			vk::WriteDescriptorSet::default()
				.dst_binding(1)
				.descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
				.buffer_info(&written),
		];
		let (number, white) = source.parameters();
		let mut constants = [0u8; PUSH_CONSTANTS_SIZE as usize];
		for (word, value) in [width, height, number, white.to_bits()].into_iter().enumerate() {
			constants[word * 4..][..4].copy_from_slice(&value.to_ne_bytes());
		}
		let compute = vk::PipelineBindPoint::COMPUTE;
		let shader = vk::PipelineStageFlags::COMPUTE_SHADER;
		// SAFETY: as `measure` and this function's contract say; the fence makes the CPU wait for
		// the GPU before the buffer is read or written again.
		unsafe {
			self.result.write_bytes(0, RESULT_WORDS);
			device.begin_command_buffer(
				commands,
				&vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
			)?;
			device.cmd_pipeline_barrier(
				commands,
				vk::PipelineStageFlags::TOP_OF_PIPE,
				shader,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&[acquire],
			);
			device.cmd_bind_pipeline(commands, compute, self.pipeline);
			(self.push_descriptor).cmd_push_descriptor_set(commands, compute, self.layout, 0, &descriptors);
			device.cmd_push_constants(commands, self.layout, vk::ShaderStageFlags::COMPUTE, 0, &constants);
			device.cmd_dispatch(commands, width.div_ceil(GROUP_PIXELS), height.div_ceil(GROUP_PIXELS), 1);
			device.cmd_pipeline_barrier(
				commands,
				shader,
				vk::PipelineStageFlags::BOTTOM_OF_PIPE | vk::PipelineStageFlags::HOST,
				vk::DependencyFlags::empty(),
				&[to_cpu],
				&[],
				&[release],
			);
			device.end_command_buffer(commands)?;
			let queue = self.context.compute_queue();
			{
				let _held = self.context.lock_queue(queue);
				let submitted = [commands];
				let submit = vk::SubmitInfo::default().command_buffers(&submitted);
				device.queue_submit(queue, &[submit], self.fence)?;
			}
			device.wait_for_fences(&[self.fence], true, u64::MAX)?;
			device.reset_fences(&[self.fence])
		}
	}
}

impl Drop for LightMeter {
	fn drop(&mut self) {
		let device = self.context.device();
		// SAFETY: `measure` waits for the GPU, so nothing uses these any more. Vulkan ignores null
		// handles, and freeing the memory unmaps it.
		unsafe {
			device.destroy_buffer(self.buffer, None);
			device.free_memory(self.memory, None);
			device.destroy_fence(self.fence, None);
			device.destroy_command_pool(self.pool, None);
			device.destroy_sampler(self.sampler, None);
			device.destroy_pipeline(self.pipeline, None);
			device.destroy_pipeline_layout(self.layout, None);
			device.destroy_descriptor_set_layout(self.set_layout, None);
		}
	}
}

const COLOR: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
	aspect_mask: vk::ImageAspectFlags::COLOR,
	base_mip_level: 0,
	level_count: 1,
	base_array_layer: 0,
	layer_count: 1,
};

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pq_matches_the_standards_points() {
		for (nits, signal) in [(0.0, 0.0), (100.0, 0.508), (1000.0, 0.7518), (10_000.0, 1.0)] {
			assert!((nits_to_pq(nits) - signal).abs() < 0.001, "{nits}");
			assert!((pq_to_nits(nits_to_pq(nits)) - nits).abs() <= nits * 0.001, "{nits}");
		}
	}

	#[test]
	fn the_light_of_a_picture() {
		let dark = nits_to_pq(10.0);
		let bright = nits_to_pq(1000.0);
		let mut pixels = vec![[dark, 0.0, dark]; 90];
		pixels.extend([[0.0, bright, dark]; 10]);
		let light = Light::of(&pixels);
		assert!((light.peak() - bright).abs() < 0.0001);
		assert!((light.brightest[0] - dark).abs() < 0.0001);
		assert!((pq_to_nits(light.percentile(50.0)) - 10.0).abs() < 0.3);
		assert!((pq_to_nits(light.percentile(95.0)) - 1000.0).abs() < 10.0);
		assert!((light.percent_up_to(100.0) - 90.0).abs() < 0.01);
		assert!((light.average_nits - 109.0).abs() < 2.0);
		assert!((light.average - (0.9 * dark + 0.1 * bright)).abs() < 0.001);
	}

	#[test]
	fn no_pixels_have_no_light() {
		assert_eq!(Light::from_result(&[0; RESULT_WORDS]), None);
	}
}
