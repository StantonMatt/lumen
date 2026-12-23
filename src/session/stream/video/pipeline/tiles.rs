//! Hashes every 32-pixel tile of a picture on the graphics card.

use std::hash::{BuildHasher as _, RandomState};

use ash::{khr, vk};
use pixelforge::VideoContext;

use super::copy::{Commands, failed};

pub(super) struct TileHash {
	commands: Commands,
	push: khr::push_descriptor::Device,
	groups: (u32, u32),
	/// Random for each stream, so that no program can draw two different tiles with the same hash.
	key: [u8; 8],
	bindings: vk::DescriptorSetLayout,
	layout: vk::PipelineLayout,
	pipeline: vk::Pipeline,
	buffer: vk::Buffer,
	memory: vk::DeviceMemory,
	hashes: *const u64,
	/// The picture being hashed, or why it can't be.
	started: Option<Result<vk::ImageView, String>>,
}

impl TileHash {
	pub fn new(context: &VideoContext, width: u32, height: u32) -> Result<Self, String> {
		let commands = Commands::new(context)?;
		let groups = (width.div_ceil(32), height.div_ceil(32));
		let device = context.device();
		let binding = |index, kind| {
			vk::DescriptorSetLayoutBinding::default()
				.binding(index)
				.descriptor_type(kind)
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE)
		};
		let both = [
			binding(0, vk::DescriptorType::SAMPLED_IMAGE),
			binding(1, vk::DescriptorType::STORAGE_BUFFER),
		];
		let key = [vk::PushConstantRange::default()
			.stage_flags(vk::ShaderStageFlags::COMPUTE)
			.size(8)];
		let code = ash::util::read_spv(&mut std::io::Cursor::new(include_bytes!("tiles.spv")))
			.map_err(|e| format!("tiles.spv: {e}"))?;
		let readable = vk::MemoryPropertyFlags::HOST_VISIBLE
			| vk::MemoryPropertyFlags::HOST_COHERENT
			| vk::MemoryPropertyFlags::HOST_CACHED;
		// SAFETY: plain creation on a live device. `drop` destroys what is made here.
		unsafe {
			let info = vk::DescriptorSetLayoutCreateInfo::default()
				.flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
				.bindings(&both);
			let bindings = device
				.create_descriptor_set_layout(&info, None)
				.map_err(failed("vkCreateDescriptorSetLayout"))?;
			let sets = [bindings];
			let info = vk::PipelineLayoutCreateInfo::default()
				.set_layouts(&sets)
				.push_constant_ranges(&key);
			let layout = device
				.create_pipeline_layout(&info, None)
				.map_err(failed("vkCreatePipelineLayout"))?;
			let shader = device
				.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)
				.map_err(failed("vkCreateShaderModule"))?;
			let stage = vk::PipelineShaderStageCreateInfo::default()
				.stage(vk::ShaderStageFlags::COMPUTE)
				.module(shader)
				.name(c"main");
			let info = vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout);
			let pipelines = device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
			device.destroy_shader_module(shader, None);
			let pipeline = pipelines.map_err(|(_, e)| failed("vkCreateComputePipelines")(e))?[0];

			let info = vk::BufferCreateInfo::default()
				.size(u64::from(groups.0 * groups.1) * 8)
				.usage(vk::BufferUsageFlags::STORAGE_BUFFER);
			let buffer = device.create_buffer(&info, None).map_err(failed("vkCreateBuffer"))?;
			let needs = device.get_buffer_memory_requirements(buffer);
			let kind = context
				.find_memory_type(needs.memory_type_bits, readable)
				.ok_or("no memory type fits the hashes")?;
			let info = vk::MemoryAllocateInfo::default()
				.allocation_size(needs.size)
				.memory_type_index(kind);
			let memory = device
				.allocate_memory(&info, None)
				.map_err(failed("vkAllocateMemory"))?;
			device
				.bind_buffer_memory(buffer, memory, 0)
				.map_err(failed("vkBindBufferMemory"))?;
			let hashes = device
				.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
				.map_err(failed("vkMapMemory"))?;
			Ok(Self {
				push: khr::push_descriptor::Device::load(context.instance(), device),
				commands,
				groups,
				key: RandomState::new().hash_one(0).to_ne_bytes(),
				bindings,
				layout,
				pipeline,
				buffer,
				memory,
				hashes: hashes.cast(),
				started: None,
			})
		}
	}

	/// Start to hash `image`, KWin's or our own, which the encoder must have got before. Nothing may write
	/// to it until `finish` returns.
	pub fn start(&mut self, image: vk::Image, kwin: bool) {
		self.started = Some(self.begin(image, kwin));
	}

	fn begin(&self, image: vk::Image, kwin: bool) -> Result<vk::ImageView, String> {
		let (columns, rows) = self.groups;
		let device = self.commands.context.device();
		let range = vk::ImageSubresourceRange::default()
			.aspect_mask(vk::ImageAspectFlags::COLOR)
			.level_count(1)
			.layer_count(1);
		let info = vk::ImageViewCreateInfo::default()
			.image(image)
			.view_type(vk::ImageViewType::TYPE_2D)
			.format(vk::Format::B8G8R8A8_UNORM)
			.subresource_range(range);
		// The encoder hands KWin's image back to KWin after each read, so take it over and do the same.
		let (theirs, ours) = if kwin {
			(
				vk::QUEUE_FAMILY_FOREIGN_EXT,
				self.commands.context.compute_queue_family(),
			)
		} else {
			(vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
		};
		let general = vk::ImageLayout::GENERAL;
		let barrier = |from, to, access| {
			[vk::ImageMemoryBarrier::default()
				.image(image)
				.old_layout(general)
				.new_layout(general)
				.src_queue_family_index(from)
				.dst_queue_family_index(to)
				.dst_access_mask(access)
				.subresource_range(range)]
		};
		let take = barrier(theirs, ours, vk::AccessFlags::SHADER_READ);
		let give = barrier(ours, theirs, vk::AccessFlags::empty());
		let written = [vk::MemoryBarrier::default()
			.src_access_mask(vk::AccessFlags::SHADER_WRITE)
			.dst_access_mask(vk::AccessFlags::HOST_READ)];
		let (all, compute, host) = (
			vk::PipelineStageFlags::ALL_COMMANDS,
			vk::PipelineStageFlags::COMPUTE_SHADER,
			vk::PipelineStageFlags::HOST,
		);
		let (flags, point) = (vk::DependencyFlags::empty(), vk::PipelineBindPoint::COMPUTE);
		// SAFETY: the last picture was finished, so nothing uses the command buffer or the hashes.
		unsafe {
			let view = device
				.create_image_view(&info, None)
				.map_err(failed("vkCreateImageView"))?;
			let picture = [vk::DescriptorImageInfo::default()
				.image_view(view)
				.image_layout(general)];
			let hashes = [vk::DescriptorBufferInfo::default()
				.buffer(self.buffer)
				.range(vk::WHOLE_SIZE)];
			let both = [
				vk::WriteDescriptorSet::default()
					.descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
					.image_info(&picture),
				vk::WriteDescriptorSet::default()
					.dst_binding(1)
					.descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
					.buffer_info(&hashes),
			];
			let started = self.commands.start(|commands| {
				device.cmd_pipeline_barrier(commands, all, compute, flags, &[], &[], &take);
				device.cmd_bind_pipeline(commands, point, self.pipeline);
				self.push
					.cmd_push_descriptor_set(commands, point, self.layout, 0, &both);
				device.cmd_push_constants(commands, self.layout, vk::ShaderStageFlags::COMPUTE, 0, &self.key);
				device.cmd_dispatch(commands, columns, rows, 1);
				device.cmd_pipeline_barrier(commands, compute, host | all, flags, &written, &[], &give);
			});
			started
				.map(|()| view)
				.inspect_err(|_| device.destroy_image_view(view, None))
		}
	}

	/// Wait until the hashes are there. `None` if nothing was started.
	///
	/// Without a time limit: the card would still read the picture while KWin draws into it again, and a
	/// hash of both would stand for a tile that never was. If the card is lost, the wait ends with an error.
	pub fn finish(&mut self) -> Option<Result<Vec<u64>, String>> {
		let view = match self.started.take()? {
			Ok(view) => view,
			Err(e) => return Some(Err(e)),
		};
		let done = self.commands.wait();
		// SAFETY: the card is done with the view and the hashes, or lost.
		let tiles = unsafe {
			self.commands.context.device().destroy_image_view(view, None);
			std::slice::from_raw_parts(self.hashes, (self.groups.0 * self.groups.1) as usize)
		};
		Some(done.map(|()| tiles.to_vec()))
	}
}

impl Drop for TileHash {
	fn drop(&mut self) {
		let device = self.commands.context.device();
		// SAFETY: every picture was finished.
		unsafe {
			device.destroy_buffer(self.buffer, None);
			device.free_memory(self.memory, None);
			device.destroy_pipeline(self.pipeline, None);
			device.destroy_pipeline_layout(self.layout, None);
			device.destroy_descriptor_set_layout(self.bindings, None);
		}
	}
}
