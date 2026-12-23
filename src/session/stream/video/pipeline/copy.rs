//! A picture that has to wait is copied into an image of our own, so that KWin gets its buffer
//! back at once. KWin uses its buffers in turn, and skips a change when the next one is still held.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::os::fd::{BorrowedFd, IntoRawFd};

use ash::vk::{self, TaggedStructure as _};
use pixelforge::encoder::external::vk_format_of;
use pixelforge::{Handoff, SourceImage, VideoContext};

use crate::capture::Buffer;

pub(super) fn failed(what: &'static str) -> impl Fn(vk::Result) -> String {
	move |e| format!("{what}: {e}")
}

/// One command buffer on the encoder's compute queue.
pub(super) struct Commands {
	pub context: VideoContext,
	pool: vk::CommandPool,
	buffer: vk::CommandBuffer,
	done: vk::Fence,
}

impl Commands {
	pub fn new(context: &VideoContext) -> Result<Self, String> {
		let device = context.device();
		let info = vk::CommandPoolCreateInfo::default().queue_family_index(context.compute_queue_family());
		// SAFETY: plain creation on a live device. `drop` destroys what is made here.
		unsafe {
			let pool = device
				.create_command_pool(&info, None)
				.map_err(failed("vkCreateCommandPool"))?;
			let info = vk::CommandBufferAllocateInfo::default()
				.command_pool(pool)
				.command_buffer_count(1);
			Ok(Self {
				context: context.clone(),
				pool,
				buffer: device
					.allocate_command_buffers(&info)
					.map_err(failed("vkAllocateCommandBuffers"))?[0],
				done: device
					.create_fence(&vk::FenceCreateInfo::default(), None)
					.map_err(failed("vkCreateFence"))?,
			})
		}
	}

	/// Run what `record` puts into the command buffer.
	///
	/// # Safety
	/// The last run must have been waited for. Everything recorded must stay alive until this one is.
	pub unsafe fn start(&self, record: impl FnOnce(vk::CommandBuffer)) -> Result<(), String> {
		let device = self.context.device();
		// SAFETY: the command buffer is idle, as the caller promises.
		unsafe {
			device
				.reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty())
				.map_err(failed("vkResetCommandPool"))?;
			let once = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
			device
				.begin_command_buffer(self.buffer, &once)
				.map_err(failed("vkBeginCommandBuffer"))?;
			record(self.buffer);
			device
				.end_command_buffer(self.buffer)
				.map_err(failed("vkEndCommandBuffer"))?;
			device.reset_fences(&[self.done]).map_err(failed("vkResetFences"))?;
			let commands = [self.buffer];
			let submit = vk::SubmitInfo::default().command_buffers(&commands);
			self.context
				.submit(self.context.compute_queue(), &[submit], self.done)
				.map_err(failed("vkQueueSubmit"))
		}
	}

	/// Wait until the card is done.
	pub fn wait(&self) -> Result<(), String> {
		// SAFETY: a wait on a live fence.
		unsafe { self.context.device().wait_for_fences(&[self.done], true, u64::MAX) }
			.map_err(failed("Waiting for the graphics card"))
	}
}

impl Drop for Commands {
	fn drop(&mut self) {
		let device = self.context.device();
		// SAFETY: everything was waited for.
		unsafe {
			device.destroy_fence(self.done, None);
			device.destroy_command_pool(self.pool, None);
		}
	}
}

struct Image {
	image: vk::Image,
	memory: vk::DeviceMemory,
	layout: vk::ImageLayout,
}

pub(super) struct FrameCopy {
	commands: Commands,
	/// KWin's buffers, imported to copy from.
	buffers: HashMap<usize, Image>,
	target: Image,
	/// `target` as the encoder reads it. Dropped first, which waits for the encoder.
	source: Option<SourceImage>,
}

impl FrameCopy {
	pub fn new(context: &VideoContext, width: u32, height: u32) -> Result<Self, String> {
		let target = image(context, width, height, None)?;
		let source = SourceImage::new(
			context,
			target.image,
			Handoff::Device {
				layout: vk::ImageLayout::GENERAL,
			},
		)
		.map_err(|e| e.to_string())?;
		Ok(Self {
			// The encoder's colour converter reads the image on this queue too, so it never changes owner.
			commands: Commands::new(context)?,
			buffers: HashMap::new(),
			target,
			source: Some(source),
		})
	}

	pub fn source(&self) -> &SourceImage {
		self.source.as_ref().expect("kept until drop")
	}

	pub fn image(&self) -> vk::Image {
		self.target.image
	}

	/// Copy `buffer` and wait until that is done.
	pub fn take(&mut self, buffer: &Buffer) -> Result<(), String> {
		// The encoder may still read the picture that was here before.
		self.source().wait_released().map_err(|e| e.to_string())?;
		let from = match self.buffers.entry(buffer.key()) {
			Entry::Occupied(entry) => entry.into_mut(),
			Entry::Vacant(entry) => entry.insert(image(
				&self.commands.context,
				buffer.width,
				buffer.height,
				Some(buffer),
			)?),
		};
		let family = self.commands.context.compute_queue_family();
		let range = vk::ImageSubresourceRange::default()
			.aspect_mask(vk::ImageAspectFlags::COLOR)
			.level_count(1)
			.layer_count(1);
		let barrier = |image, from, to, owners: (u32, u32), access: (vk::AccessFlags, vk::AccessFlags)| {
			vk::ImageMemoryBarrier::default()
				.image(image)
				.old_layout(from)
				.new_layout(to)
				.src_queue_family_index(owners.0)
				.dst_queue_family_index(owners.1)
				.src_access_mask(access.0)
				.dst_access_mask(access.1)
				.subresource_range(range)
		};
		let (kwin, ours) = (
			vk::QUEUE_FAMILY_EXTERNAL,
			(vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED),
		);
		let (none, read, write) = (
			vk::AccessFlags::empty(),
			vk::AccessFlags::TRANSFER_READ,
			vk::AccessFlags::TRANSFER_WRITE,
		);
		let (general, src, dst) = (
			vk::ImageLayout::GENERAL,
			vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
			vk::ImageLayout::TRANSFER_DST_OPTIMAL,
		);
		let before = [
			barrier(from.image, from.layout, src, (kwin, family), (none, read)),
			barrier(self.target.image, vk::ImageLayout::UNDEFINED, dst, ours, (none, write)),
		];
		let after = [
			barrier(from.image, src, general, (family, kwin), (none, none)),
			barrier(
				self.target.image,
				dst,
				general,
				ours,
				(write, vk::AccessFlags::MEMORY_READ),
			),
		];
		let layers = vk::ImageSubresourceLayers::default()
			.aspect_mask(vk::ImageAspectFlags::COLOR)
			.layer_count(1);
		let region = vk::ImageCopy::default()
			.src_subresource(layers)
			.dst_subresource(layers)
			.extent(vk::Extent3D {
				width: buffer.width,
				height: buffer.height,
				depth: 1,
			});
		let device = self.commands.context.device();
		let (transfer, all) = (vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::ALL_COMMANDS);
		let flags = vk::DependencyFlags::empty();
		// SAFETY: both images are idle, and the caller keeps `buffer` until this returns.
		unsafe {
			self.commands.start(|commands| {
				device.cmd_pipeline_barrier(commands, all, transfer, flags, &[], &[], &before);
				device.cmd_copy_image(commands, from.image, src, self.target.image, dst, &[region]);
				device.cmd_pipeline_barrier(commands, transfer, all, flags, &[], &[], &after);
			})?;
		}
		from.layout = general;
		self.commands.wait()
	}

	/// KWin no longer uses the buffer with this key.
	pub fn forget(&mut self, key: usize) {
		if let Some(image) = self.buffers.remove(&key) {
			image.destroy(&self.commands.context);
		}
	}

	pub fn forget_all(&mut self) {
		for (_, image) in self.buffers.drain() {
			image.destroy(&self.commands.context);
		}
	}
}

impl Drop for FrameCopy {
	fn drop(&mut self) {
		self.source = None;
		self.forget_all();
		self.target.destroy(&self.commands.context);
	}
}

impl Image {
	fn destroy(&self, context: &VideoContext) {
		// SAFETY: the callers know that no work on the image is left.
		unsafe {
			context.device().destroy_image(self.image, None);
			context.device().free_memory(self.memory, None);
		}
	}
}

/// An image in KWin's memory to copy from, or without a buffer one of our own to copy into.
fn image(context: &VideoContext, width: u32, height: u32, buffer: Option<&Buffer>) -> Result<Image, String> {
	let device = context.device();
	let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
	let planes: Vec<_> = buffer
		.iter()
		.flat_map(|b| &b.planes)
		.map(|&(offset, row_pitch)| vk::SubresourceLayout {
			offset,
			row_pitch,
			..Default::default()
		})
		.collect();
	let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
	let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default().plane_layouts(&planes);
	let mut info = vk::ImageCreateInfo::default()
		.image_type(vk::ImageType::TYPE_2D)
		.format(vk::Format::B8G8R8A8_UNORM)
		.extent(vk::Extent3D {
			width,
			height,
			depth: 1,
		})
		.mip_levels(1)
		.array_layers(1)
		.samples(vk::SampleCountFlags::TYPE_1)
		.usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED);
	if let Some(buffer) = buffer {
		if vk_format_of(buffer.format) != Some(info.format) {
			return Err(format!("cannot copy buffers of format {:#x}", buffer.format));
		}
		modifier = modifier.drm_format_modifier(buffer.modifier);
		info = info
			.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
			.usage(vk::ImageUsageFlags::TRANSFER_SRC)
			.push(&mut external)
			.push(&mut modifier);
	}
	// SAFETY: the structures above outlive the calls, and a failure frees what was made before it.
	unsafe {
		let image = device.create_image(&info, None).map_err(failed("vkCreateImage"))?;
		let memory = allocate(context, image, buffer).and_then(|memory| {
			let bound = device.bind_image_memory(image, memory, 0);
			bound.map(|()| memory).map_err(|e| {
				device.free_memory(memory, None);
				format!("vkBindImageMemory: {e}")
			})
		});
		memory
			.map(|memory| Image {
				image,
				memory,
				layout: vk::ImageLayout::UNDEFINED,
			})
			.inspect_err(|_| device.destroy_image(image, None))
	}
}

/// # Safety
/// `image` must be a live image without memory, made for `buffer` if there is one.
unsafe fn allocate(
	context: &VideoContext,
	image: vk::Image,
	buffer: Option<&Buffer>,
) -> Result<vk::DeviceMemory, String> {
	let device = context.device();
	let needs = unsafe { device.get_image_memory_requirements(image) };
	let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
	let mut import = vk::ImportMemoryFdInfoKHR::default();
	let mut info = vk::MemoryAllocateInfo::default()
		.allocation_size(needs.size)
		.push(&mut dedicated);
	let kind = if let Some(buffer) = buffer {
		let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
		let mut allowed = vk::MemoryFdPropertiesKHR::default();
		unsafe {
			ash::khr::external_memory_fd::Device::load(context.instance(), device).get_memory_fd_properties(
				handle,
				buffer.fd,
				&mut allowed,
			)
		}
		.map_err(failed("vkGetMemoryFdPropertiesKHR"))?;
		// SAFETY: the buffer's fd stays open while the frame is handled.
		let fd = unsafe { BorrowedFd::borrow_raw(buffer.fd) }
			.try_clone_to_owned()
			.map_err(|e| e.to_string())?;
		// Vulkan owns the fd from here, even if the import fails on NVIDIA.
		import = import.handle_type(handle).fd(fd.into_raw_fd());
		info = info.push(&mut import);
		context.find_memory_type(
			needs.memory_type_bits & allowed.memory_type_bits,
			vk::MemoryPropertyFlags::empty(),
		)
	} else {
		context.find_memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
	};
	info = info.memory_type_index(kind.ok_or("no memory type fits the image")?);
	unsafe { device.allocate_memory(&info, None) }.map_err(failed("vkAllocateMemory"))
}
