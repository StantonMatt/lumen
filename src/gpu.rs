//! The Vulkan instance lumen keeps once a stream has used it.
//!
//! Creating an instance for every stream makes the Vulkan loader unload the
//! driver after each stream and load it again for the next one. NVIDIA's driver
//! does not survive that: `libnvidia-tls.so` uses static TLS, which glibc does
//! not give back on unload, so after about 26 reloads `vkCreateInstance` fails
//! with `VK_ERROR_INCOMPATIBLE_DRIVER`. So the instance is made on the first
//! stream and kept; each stream still gets a device of its own, and dropping
//! the device frees the memory the stream used.

use std::sync::{Mutex, PoisonError};

use pixelforge::{Codec, VideoContext, VideoContextBuilder, VideoInstance};

static INSTANCE: Mutex<Option<VideoInstance>> = Mutex::new(None);

fn builder() -> VideoContextBuilder {
	VideoContextBuilder::new().app_name("lumen")
}

/// A new video context, with a device of its own that can encode `codec`, on the shared instance.
pub fn video_context(codec: Codec) -> Result<VideoContext, String> {
	let instance = {
		let mut instance = INSTANCE.lock().unwrap_or_else(PoisonError::into_inner);
		match instance.as_ref() {
			Some(instance) => instance.clone(),
			None => instance
				.insert(builder().build_instance().map_err(|e| e.to_string())?)
				.clone(),
		}
	};
	builder()
		.require_encode(codec)
		.build_on(&instance)
		.map_err(|e| e.to_string())
}
