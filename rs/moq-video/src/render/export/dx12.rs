//! The Direct3D12 route: render targets shared with a Direct3D11 device on the
//! same adapter, converted to NV12 there for Media Foundation.
//!
//! wgpu draws into a BGRA texture created shareable on its own D3D12 device, and
//! the D3D11 device opens the same memory. Once wgpu's copy lands, the D3D11
//! video processor converts it into an NV12 texture the encoder reads, the same
//! conversion a Windows.Graphics.Capture frame takes. A slot is drawn into again
//! only once that conversion has finished reading it.

use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, LUID};
use windows::Win32::Graphics::Direct3D11::{
	D3D11_QUERY_DESC, D3D11_QUERY_EVENT, ID3D11Device, ID3D11Device1, ID3D11Query, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::{
	D3D12_CPU_PAGE_PROPERTY_UNKNOWN, D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT,
	D3D12_MEMORY_POOL_UNKNOWN, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
	D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
	D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
use windows::core::{BOOL, Interface};

use super::{Blit, Exporter, err, extent, finish};
use crate::frame::d3d11::{self, Texture};
use crate::{Color, Error, Size, Surface};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

fn pack_luid(luid: LUID) -> u64 {
	crate::mf::pack_2x32(luid.HighPart as u32, luid.LowPart)
}

pub(super) struct Export {
	device: wgpu::Device,
	queue: wgpu::Queue,
	raw: ID3D12Device,
	pub(super) adapter_luid: u64,
	/// The encoder's device, on wgpu's adapter.
	d3d11: ID3D11Device,
	size: Size,
	color: Color,
	blit: Blit,
	pool: Arc<Mutex<Pool>>,
}

/// Slots not held by a [`Copy`].
#[derive(Default)]
struct Pool {
	free: Vec<Slot>,
	/// Slots in existence, up to [`Exporter::DEPTH`].
	allocated: usize,
}

/// One shared render target, seen by both devices.
struct Slot {
	view: wgpu::TextureView,
	shared: ID3D11Texture2D,
	/// Signals once the last conversion finished reading the slot.
	read: Option<ID3D11Query>,
}

impl Export {
	/// Fails when `device` is not a Direct3D12 device, `size` has an odd edge
	/// NV12 cannot hold, or the adapter cannot convert a shared texture to NV12.
	pub fn open(device: &wgpu::Device, queue: &wgpu::Queue, size: Size, color: Color) -> Result<Self, Error> {
		// SAFETY: the raw device is retained before the guard drops.
		let Some(raw) = (unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }).map(|hal| hal.raw_device().clone()) else {
			return Err(err(
				"it is not a Direct3D12 device; open wgpu on its Direct3D12 backend",
			));
		};
		if !size.width.is_multiple_of(2) || !size.height.is_multiple_of(2) {
			return Err(err(format!("NV12 cannot hold {size}, which has an odd edge")));
		}

		// Sharing a texture needs both devices on one adapter.
		let luid = unsafe { raw.GetAdapterLuid() };
		let factory: IDXGIFactory4 =
			unsafe { CreateDXGIFactory1() }.map_err(|e| err(format!("CreateDXGIFactory1: {e}")))?;
		let adapter: IDXGIAdapter =
			unsafe { factory.EnumAdapterByLuid(luid) }.map_err(|e| err(format!("EnumAdapterByLuid: {e}")))?;
		// The conversion to NV12 runs on the video processor, which a software
		// adapter (WARP) does not have.
		let d3d11 = d3d11::create_device(Some(&adapter))
			.map_err(|e| err(format!("its adapter cannot open a Direct3D11 video device: {e}")))?;

		let export = Self {
			device: device.clone(),
			queue: queue.clone(),
			raw,
			adapter_luid: pack_luid(luid),
			d3d11,
			size,
			color,
			blit: Blit::new(device, FORMAT),
			pool: Arc::default(),
		};
		// Checked once here, so a driver without the video processor conversion
		// fails setup rather than the first copy.
		let slot = export.reserve()?.expect("an unused pool has room");
		if let Err(e) = Texture::capture(&export.d3d11, &slot.shared, size, None, Some(color)) {
			return Err(err(format!("its adapter cannot convert a shared texture to NV12: {e}")));
		}
		export.pool.lock().unwrap().free.push(slot);
		Ok(export)
	}

	pub fn copy(&mut self, texture: &wgpu::Texture) -> Result<Option<Copy>, Error> {
		let Some(slot) = self.reserve()? else {
			return Ok(None);
		};
		let submission = match self.blit.submit(&self.device, &self.queue, texture, &slot.view) {
			Ok(submission) => submission,
			Err(error) => {
				self.pool.lock().unwrap().free.push(slot);
				return Err(error);
			}
		};
		Ok(Some(Copy {
			slot: Some(slot),
			submission,
			device: self.d3d11.clone(),
			size: self.size,
			color: self.color,
			pool: self.pool.clone(),
		}))
	}

	/// A slot no conversion is still reading, or `None` when all
	/// [`Exporter::DEPTH`] are busy.
	fn reserve(&self) -> Result<Option<Slot>, Error> {
		let mut pool = self.pool.lock().unwrap();
		let context =
			unsafe { self.d3d11.GetImmediateContext() }.map_err(|e| err(format!("GetImmediateContext: {e}")))?;
		let idle = pool.free.iter().position(|slot| {
			slot.read.as_ref().is_none_or(|query| {
				// An event query writes TRUE once the GPU has passed it, and
				// nothing before.
				let mut done = BOOL(0);
				let size = std::mem::size_of::<BOOL>() as u32;
				let data = Some((&raw mut done).cast());
				unsafe { context.GetData(query, data, size, 0) }.is_ok() && done.as_bool()
			})
		});
		if let Some(index) = idle {
			return Ok(Some(pool.free.swap_remove(index)));
		}
		if pool.allocated == Exporter::DEPTH {
			return Ok(None);
		}
		let slot = self.allocate()?;
		pool.allocated += 1;
		Ok(Some(slot))
	}

	fn allocate(&self) -> Result<Slot, Error> {
		let heap = D3D12_HEAP_PROPERTIES {
			Type: D3D12_HEAP_TYPE_DEFAULT,
			CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
			MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
			CreationNodeMask: 0,
			VisibleNodeMask: 0,
		};
		let desc = D3D12_RESOURCE_DESC {
			Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
			Alignment: 0,
			Width: u64::from(self.size.width),
			Height: self.size.height,
			DepthOrArraySize: 1,
			MipLevels: 1,
			Format: DXGI_FORMAT_B8G8R8A8_UNORM,
			SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
			Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
			// Simultaneous access lets the D3D11 device read it with no state
			// transition, once wgpu's write has finished.
			Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
		};
		let mut resource: Option<ID3D12Resource> = None;
		unsafe {
			self.raw.CreateCommittedResource(
				&heap,
				D3D12_HEAP_FLAG_SHARED,
				&desc,
				D3D12_RESOURCE_STATE_COMMON,
				None,
				&mut resource,
			)
		}
		.map_err(|e| err(format!("CreateCommittedResource: {e}")))?;
		let resource = resource.ok_or_else(|| err("CreateCommittedResource returned null"))?;

		let handle = unsafe { self.raw.CreateSharedHandle(&resource, None, GENERIC_ALL.0, None) }
			.map_err(|e| err(format!("CreateSharedHandle: {e}")))?;
		let shared = self
			.d3d11
			.cast::<ID3D11Device1>()
			.and_then(|device| unsafe { device.OpenSharedResource1::<ID3D11Texture2D>(handle) });
		// The D3D11 texture holds the memory open; the handle only carried it over.
		let _ = unsafe { CloseHandle(handle) };
		let shared = shared.map_err(|e| err(format!("OpenSharedResource1: {e}")))?;

		let descriptor = wgpu::TextureDescriptor {
			label: Some("moq-video export"),
			size: extent(self.size),
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format: FORMAT,
			usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
			texture_binding_view_dimension: None,
			view_formats: &[],
		};
		// SAFETY: the resource is a 2D, single-level, single-sample BGRA8 texture
		// of this extent on wgpu's own device, allowed as a render target, and in
		// the common state wgpu takes an uninitialized texture to be in.
		let texture = unsafe {
			let hal = wgpu::hal::dx12::Device::texture_from_raw(
				resource,
				FORMAT,
				wgpu::TextureDimension::D2,
				extent(self.size),
				1,
				1,
				None,
			);
			self.device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
				hal,
				&descriptor,
				wgpu::TextureUses::UNINITIALIZED,
				true,
			)
		};
		Ok(Slot {
			view: texture.create_view(&Default::default()),
			shared,
			read: None,
		})
	}
}

/// One copy in flight. Dropping it gives its slot back.
pub(super) struct Copy {
	slot: Option<Slot>,
	submission: wgpu::SubmissionIndex,
	device: ID3D11Device,
	size: Size,
	color: Color,
	pool: Arc<Mutex<Pool>>,
}

impl Copy {
	pub fn wait(mut self, device: &wgpu::Device) -> Result<Surface, Error> {
		// Created up front, so no failure leaves a conversion reading the slot
		// with nothing to say when it ends.
		let desc = D3D11_QUERY_DESC {
			Query: D3D11_QUERY_EVENT,
			MiscFlags: 0,
		};
		let mut query: Option<ID3D11Query> = None;
		unsafe { self.device.CreateQuery(&desc, Some(&mut query)) }.map_err(|e| err(format!("CreateQuery: {e}")))?;
		let query = query.ok_or_else(|| err("CreateQuery returned null"))?;
		let context =
			unsafe { self.device.GetImmediateContext() }.map_err(|e| err(format!("GetImmediateContext: {e}")))?;

		finish(device, self.submission.clone())?;
		let slot = self.slot.as_mut().expect("held until drop");
		let texture = Texture::capture(&self.device, &slot.shared, self.size, None, Some(self.color))?;
		unsafe {
			context.End(&query);
			// Submits the conversion now rather than whenever the context next
			// fills, so the query comes true without anyone else's help.
			context.Flush();
		}
		slot.read = Some(query);
		Ok(Surface::Texture(texture))
	}
}

impl Drop for Copy {
	fn drop(&mut self) {
		if let Some(slot) = self.slot.take() {
			self.pool.lock().unwrap().free.push(slot);
		}
	}
}

#[cfg(test)]
mod tests;
