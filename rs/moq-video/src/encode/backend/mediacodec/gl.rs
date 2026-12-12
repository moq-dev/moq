//! Drawing an `AHardwareBuffer` into the MediaCodec encoder's input surface.
//!
//! MediaCodec takes a GPU picture only through a surface it consumes, and the
//! NDK has no call that queues an existing buffer onto one, so each picture is
//! drawn: the buffer is imported as an EGL image, sampled as an external
//! texture, and rendered into an EGL window surface on the codec's input. The
//! draw is also where a picture scales to the encoded size. Nothing reads the
//! pixels back on the CPU.
//!
//! The input is a persistent surface, so the EGL surface on it outlives each
//! codec: a codec drained to end of stream is replaced by a new one attached to
//! the same surface, with no new context.
//!
//! The context is created on, and only ever made current on, the encoder's
//! thread: the backend is not `Send`, so it never leaves the thread that opened
//! it (see `encode::sink`).

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

use ndk::native_window::NativeWindow;

use super::super::texcoords::coords;
use crate::frame::android::HardwareBuffer;
use crate::{Error, Size};

type EGLDisplay = *mut c_void;
type EGLConfig = *mut c_void;
type EGLContext = *mut c_void;
type EGLSurface = *mut c_void;
type EGLClientBuffer = *mut c_void;
type EGLImageKHR = *mut c_void;
type EGLint = i32;
type EGLBoolean = u32;
type EGLenum = u32;

type GLuint = u32;
type GLint = i32;
type GLenum = u32;
type GLsizei = i32;
type GLboolean = u8;
type GLfloat = f32;

const EGL_FALSE: EGLBoolean = 0;
const EGL_TRUE: EGLint = 1;
const EGL_NONE: EGLint = 0x3038;
const EGL_ALPHA_SIZE: EGLint = 0x3021;
const EGL_BLUE_SIZE: EGLint = 0x3022;
const EGL_GREEN_SIZE: EGLint = 0x3023;
const EGL_RED_SIZE: EGLint = 0x3024;
const EGL_SURFACE_TYPE: EGLint = 0x3033;
const EGL_WINDOW_BIT: EGLint = 0x0004;
const EGL_RENDERABLE_TYPE: EGLint = 0x3040;
const EGL_OPENGL_ES2_BIT: EGLint = 0x0004;
const EGL_CONTEXT_CLIENT_VERSION: EGLint = 0x3098;
const EGL_IMAGE_PRESERVED_KHR: EGLint = 0x30D2;
/// `EGL_ANDROID_recordable`: a config whose window surface a video encoder can consume.
const EGL_RECORDABLE_ANDROID: EGLint = 0x3142;
/// `EGL_ANDROID_image_native_buffer`: an EGL image over an `AHardwareBuffer`.
const EGL_NATIVE_BUFFER_ANDROID: EGLenum = 0x3140;

const GL_NO_ERROR: GLenum = 0;
const GL_FALSE: GLboolean = 0;
const GL_FLOAT: GLenum = 0x1406;
const GL_TRIANGLE_STRIP: GLenum = 0x0005;
const GL_TEXTURE0: GLenum = 0x84C0;
/// `GL_OES_EGL_image_external`: a texture sampled through the platform's YUV conversion.
const GL_TEXTURE_EXTERNAL_OES: GLenum = 0x8D65;
const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
const GL_LINEAR: GLint = 0x2601;
const GL_CLAMP_TO_EDGE: GLint = 0x812F;
const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
const GL_VERTEX_SHADER: GLenum = 0x8B31;
const GL_COMPILE_STATUS: GLenum = 0x8B81;
const GL_LINK_STATUS: GLenum = 0x8B82;
const GL_INFO_LOG_LENGTH: GLenum = 0x8B84;

#[link(name = "EGL")]
unsafe extern "C" {
	fn eglGetDisplay(display: *mut c_void) -> EGLDisplay;
	fn eglInitialize(display: EGLDisplay, major: *mut EGLint, minor: *mut EGLint) -> EGLBoolean;
	fn eglChooseConfig(
		display: EGLDisplay,
		attributes: *const EGLint,
		configs: *mut EGLConfig,
		size: EGLint,
		count: *mut EGLint,
	) -> EGLBoolean;
	fn eglCreateContext(
		display: EGLDisplay,
		config: EGLConfig,
		share: EGLContext,
		attributes: *const EGLint,
	) -> EGLContext;
	fn eglCreateWindowSurface(
		display: EGLDisplay,
		config: EGLConfig,
		window: *mut c_void,
		attributes: *const EGLint,
	) -> EGLSurface;
	fn eglMakeCurrent(display: EGLDisplay, draw: EGLSurface, read: EGLSurface, context: EGLContext) -> EGLBoolean;
	fn eglGetCurrentContext() -> EGLContext;
	fn eglSwapBuffers(display: EGLDisplay, surface: EGLSurface) -> EGLBoolean;
	fn eglDestroySurface(display: EGLDisplay, surface: EGLSurface) -> EGLBoolean;
	fn eglDestroyContext(display: EGLDisplay, context: EGLContext) -> EGLBoolean;
	fn eglGetError() -> EGLint;
	fn eglGetProcAddress(name: *const c_char) -> *mut c_void;
}

#[link(name = "GLESv2")]
unsafe extern "C" {
	fn glCreateShader(kind: GLenum) -> GLuint;
	fn glShaderSource(shader: GLuint, count: GLsizei, source: *const *const c_char, length: *const GLint);
	fn glCompileShader(shader: GLuint);
	fn glGetShaderiv(shader: GLuint, name: GLenum, value: *mut GLint);
	fn glGetShaderInfoLog(shader: GLuint, size: GLsizei, length: *mut GLsizei, log: *mut c_char);
	fn glDeleteShader(shader: GLuint);
	fn glCreateProgram() -> GLuint;
	fn glAttachShader(program: GLuint, shader: GLuint);
	fn glLinkProgram(program: GLuint);
	fn glGetProgramiv(program: GLuint, name: GLenum, value: *mut GLint);
	fn glGetProgramInfoLog(program: GLuint, size: GLsizei, length: *mut GLsizei, log: *mut c_char);
	fn glDeleteProgram(program: GLuint);
	fn glUseProgram(program: GLuint);
	fn glGetAttribLocation(program: GLuint, name: *const c_char) -> GLint;
	fn glGetUniformLocation(program: GLuint, name: *const c_char) -> GLint;
	fn glUniform1i(location: GLint, value: GLint);
	fn glGenTextures(count: GLsizei, textures: *mut GLuint);
	fn glDeleteTextures(count: GLsizei, textures: *const GLuint);
	fn glActiveTexture(unit: GLenum);
	fn glBindTexture(target: GLenum, texture: GLuint);
	fn glTexParameteri(target: GLenum, name: GLenum, value: GLint);
	fn glViewport(x: GLint, y: GLint, width: GLsizei, height: GLsizei);
	fn glVertexAttribPointer(
		index: GLuint,
		size: GLint,
		kind: GLenum,
		normalized: GLboolean,
		stride: GLsizei,
		pointer: *const c_void,
	);
	fn glEnableVertexAttribArray(index: GLuint);
	fn glDrawArrays(mode: GLenum, first: GLint, count: GLsizei);
	fn glFinish();
	fn glGetError() -> GLenum;
}

// Extension entry points, looked up rather than linked: the platform's EGL
// loader provides each, and asking for it is how a missing one fails at open
// rather than at load.
type GetNativeClientBuffer = unsafe extern "C" fn(buffer: *const c_void) -> EGLClientBuffer;
type CreateImage = unsafe extern "C" fn(
	display: EGLDisplay,
	context: EGLContext,
	target: EGLenum,
	buffer: EGLClientBuffer,
	attributes: *const EGLint,
) -> EGLImageKHR;
type DestroyImage = unsafe extern "C" fn(display: EGLDisplay, image: EGLImageKHR) -> EGLBoolean;
type PresentationTime = unsafe extern "C" fn(display: EGLDisplay, surface: EGLSurface, nanos: i64) -> EGLBoolean;
type ImageTargetTexture = unsafe extern "C" fn(target: GLenum, image: EGLImageKHR);

struct Extensions {
	get_native_client_buffer: GetNativeClientBuffer,
	create_image: CreateImage,
	destroy_image: DestroyImage,
	presentation_time: PresentationTime,
	image_target_texture: ImageTargetTexture,
}

impl Extensions {
	fn load() -> Result<Self, Error> {
		/// The entry point called `name`, as the function type the caller names.
		///
		/// # Safety
		///
		/// `F` must be the `extern "C"` signature the extension declares for `name`.
		unsafe fn lookup<F: Copy>(name: &CStr) -> Result<F, Error> {
			// SAFETY: `name` is NUL-terminated, and the lookup only reads it.
			let address = unsafe { eglGetProcAddress(name.as_ptr()) };
			if address.is_null() {
				return Err(Error::Unsupported(format!(
					"this device's EGL has no {}",
					name.to_string_lossy()
				)));
			}
			// SAFETY: a function pointer and `*mut c_void` share a size on every
			// Android ABI, and the caller names the signature `name` has.
			Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&address) })
		}

		// SAFETY: each type alias above is the signature its extension specifies.
		unsafe {
			Ok(Self {
				get_native_client_buffer: lookup(c"eglGetNativeClientBufferANDROID")?,
				create_image: lookup(c"eglCreateImageKHR")?,
				destroy_image: lookup(c"eglDestroyImageKHR")?,
				presentation_time: lookup(c"eglPresentationTimeANDROID")?,
				image_target_texture: lookup(c"glEGLImageTargetTexture2DOES")?,
			})
		}
	}
}

const VERTEX: &CStr = c"attribute vec2 position;
attribute vec2 coord;
varying vec2 sample;
void main() {
	gl_Position = vec4(position, 0.0, 1.0);
	sample = coord;
}
";

const FRAGMENT: &CStr = c"#extension GL_OES_EGL_image_external : require
precision mediump float;
uniform samplerExternalOES picture;
varying vec2 sample;
void main() {
	gl_FragColor = texture2D(picture, sample);
}
";

/// The quad covering the whole viewport, as a triangle strip: bottom left,
/// bottom right, top left, top right, the order [`coords`] samples in.
const POSITIONS: [GLfloat; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];

/// An EGL context drawing into a codec's persistent input surface.
pub(super) struct Input {
	display: EGLDisplay,
	context: EGLContext,
	surface: EGLSurface,
	program: GLuint,
	texture: GLuint,
	position: GLuint,
	coord: GLuint,
	extensions: Extensions,
	/// Declared last so it is released after the EGL surface drawing into it.
	window: NativeWindow,
}

impl Input {
	/// Draw into `window`, a persistent input surface, at the encoded `size`.
	pub(super) fn new(window: NativeWindow, size: Size) -> Result<Self, Error> {
		let extensions = Extensions::load()?;
		let (width, height) = (gl_size(size.width)?, gl_size(size.height)?);
		// Buffers are allocated at the encoded size whatever the codec's consumer
		// side defaults to.
		window
			.set_buffers_geometry(width, height, None)
			.map_err(|e| Error::codec(anyhow::anyhow!("failed to size the encoder's input surface: {e}")))?;

		// SAFETY: the default display is always a valid argument.
		let display = unsafe { eglGetDisplay(ptr::null_mut()) };
		if display.is_null() {
			return Err(egl("eglGetDisplay"));
		}
		// Initializing an initialized display is a no-op, and Android counts
		// neither, so the display is never terminated here: another context in
		// this process may be using it.
		// SAFETY: `display` is the default display; null version outputs are allowed.
		if unsafe { eglInitialize(display, ptr::null_mut(), ptr::null_mut()) } == EGL_FALSE {
			return Err(egl("eglInitialize"));
		}

		let attributes = [
			EGL_RED_SIZE,
			8,
			EGL_GREEN_SIZE,
			8,
			EGL_BLUE_SIZE,
			8,
			EGL_ALPHA_SIZE,
			8,
			EGL_RENDERABLE_TYPE,
			EGL_OPENGL_ES2_BIT,
			EGL_SURFACE_TYPE,
			EGL_WINDOW_BIT,
			EGL_RECORDABLE_ANDROID,
			EGL_TRUE,
			EGL_NONE,
		];
		let mut config: EGLConfig = ptr::null_mut();
		let mut count: EGLint = 0;
		// SAFETY: the attribute list is `EGL_NONE` terminated and the output has room for one config.
		if unsafe { eglChooseConfig(display, attributes.as_ptr(), &mut config, 1, &mut count) } == EGL_FALSE {
			return Err(egl("eglChooseConfig"));
		}
		if count < 1 {
			return Err(Error::Unsupported(
				"this device's EGL has no recordable RGBA8888 window config".to_string(),
			));
		}

		let context_attributes = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
		// SAFETY: `config` came from this display, and the attribute list is terminated.
		let context = unsafe { eglCreateContext(display, config, ptr::null_mut(), context_attributes.as_ptr()) };
		if context.is_null() {
			return Err(egl("eglCreateContext"));
		}
		// From here on, `Drop` releases what was made, so a later failure cleans up.
		let mut input = Self {
			display,
			context,
			surface: ptr::null_mut(),
			program: 0,
			texture: 0,
			position: 0,
			coord: 0,
			extensions,
			window,
		};

		let none = [EGL_NONE];
		// SAFETY: the window is a live `ANativeWindow`, held by `input` for as long
		// as the surface drawing into it, and the attribute list is terminated.
		input.surface =
			unsafe { eglCreateWindowSurface(display, config, input.window.ptr().as_ptr().cast(), none.as_ptr()) };
		if input.surface.is_null() {
			return Err(egl("eglCreateWindowSurface"));
		}
		input.make_current()?;

		input.program = program()?;
		// SAFETY: the context is current, and `program` linked in it.
		unsafe {
			input.position = attribute(input.program, c"position")?;
			input.coord = attribute(input.program, c"coord")?;
			glUseProgram(input.program);
			glUniform1i(glGetUniformLocation(input.program, c"picture".as_ptr()), 0);
			glGenTextures(1, &mut input.texture);
			glActiveTexture(GL_TEXTURE0);
			glBindTexture(GL_TEXTURE_EXTERNAL_OES, input.texture);
			glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
			glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
			glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
			glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
			glEnableVertexAttribArray(input.position);
			glEnableVertexAttribArray(input.coord);
			glViewport(0, 0, width, height);
		}
		gl("set up the input surface's pipeline")?;
		Ok(input)
	}

	/// The persistent input surface a codec attaches to.
	pub(super) fn window(&self) -> &NativeWindow {
		&self.window
	}

	/// Draw `buffer` scaled to the encoded size and queue it to the codec,
	/// stamped `nanos`, the presentation time the codec echoes back.
	///
	/// Waits for the draw to finish before returning: the picture goes back to
	/// its producer when the frame drops, which may be right after this returns,
	/// and a draw still reading it then would sample the next picture written
	/// over it. Queuing can also wait for the codec to free an input buffer, which
	/// is the backpressure a camera's latest-frame channel absorbs upstream.
	pub(super) fn draw(&mut self, buffer: &HardwareBuffer, nanos: i64) -> Result<(), Error> {
		self.make_current()?;
		let image = self.import(buffer)?;
		let coords = coords(buffer.allocation, buffer.left, buffer.top, buffer.width, buffer.height);
		// SAFETY: the context is current with the texture and program set up in
		// `new`; `image.0` is a live EGL image; both vertex arrays outlive the draw,
		// which reads them before `glDrawArrays` returns.
		unsafe {
			glBindTexture(GL_TEXTURE_EXTERNAL_OES, self.texture);
			(self.extensions.image_target_texture)(GL_TEXTURE_EXTERNAL_OES, image.0);
			glVertexAttribPointer(self.position, 2, GL_FLOAT, GL_FALSE, 0, POSITIONS.as_ptr().cast());
			glVertexAttribPointer(self.coord, 2, GL_FLOAT, GL_FALSE, 0, coords.as_ptr().cast());
			glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
			glFinish();
		}
		gl("draw a picture into the encoder's input surface")?;
		drop(image);

		// SAFETY: the display and surface are this input's own and live.
		unsafe {
			if (self.extensions.presentation_time)(self.display, self.surface, nanos) == EGL_FALSE {
				return Err(egl("eglPresentationTimeANDROID"));
			}
			if eglSwapBuffers(self.display, self.surface) == EGL_FALSE {
				return Err(egl("eglSwapBuffers"));
			}
		}
		Ok(())
	}

	fn make_current(&self) -> Result<(), Error> {
		// SAFETY: the display, surface, and context are this input's own and live,
		// and the context is only ever current on this (the encoder's) thread.
		if unsafe { eglMakeCurrent(self.display, self.surface, self.surface, self.context) } == EGL_FALSE {
			return Err(egl("eglMakeCurrent"));
		}
		Ok(())
	}

	/// An EGL image over `buffer`'s allocation, destroyed when dropped.
	fn import(&self, buffer: &HardwareBuffer) -> Result<Image<'_>, Error> {
		// SAFETY: `buffer.buffer()` is a live `AHardwareBuffer*` for as long as
		// `buffer` is borrowed, which outlasts the image made from it here.
		let client = unsafe { (self.extensions.get_native_client_buffer)(buffer.buffer().as_ptr()) };
		if client.is_null() {
			return Err(egl("eglGetNativeClientBufferANDROID"));
		}
		let attributes = [EGL_IMAGE_PRESERVED_KHR, EGL_TRUE, EGL_NONE];
		// SAFETY: `client` wraps a live hardware buffer, an `EGL_NATIVE_BUFFER_ANDROID`
		// image takes no context, and the attribute list is terminated.
		let image = unsafe {
			(self.extensions.create_image)(
				self.display,
				ptr::null_mut(),
				EGL_NATIVE_BUFFER_ANDROID,
				client,
				attributes.as_ptr(),
			)
		};
		if image.is_null() {
			return Err(egl("eglCreateImageKHR"));
		}
		Ok(Image(image, self))
	}
}

impl Drop for Input {
	fn drop(&mut self) {
		// SAFETY: every handle is this input's own; each is released once, and the
		// context is unbound from this thread before it is destroyed.
		unsafe {
			if !self.surface.is_null() && self.make_current().is_ok() {
				glDeleteTextures(1, &self.texture);
				glDeleteProgram(self.program);
			}
			if eglGetCurrentContext() == self.context {
				eglMakeCurrent(self.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
			}
			if !self.surface.is_null() {
				eglDestroySurface(self.display, self.surface);
			}
			eglDestroyContext(self.display, self.context);
		}
	}
}

/// An EGL image destroyed on drop.
struct Image<'a>(EGLImageKHR, &'a Input);

impl Drop for Image<'_> {
	fn drop(&mut self) {
		// SAFETY: the image was created on this display and is destroyed once.
		unsafe { (self.1.extensions.destroy_image)(self.1.display, self.0) };
	}
}

/// Compile and link the pass-through program.
fn program() -> Result<GLuint, Error> {
	let vertex = shader(GL_VERTEX_SHADER, VERTEX)?;
	let fragment = match shader(GL_FRAGMENT_SHADER, FRAGMENT) {
		Ok(fragment) => fragment,
		Err(err) => {
			// SAFETY: `vertex` was created in the current context.
			unsafe { glDeleteShader(vertex) };
			return Err(err);
		}
	};
	// SAFETY: the context is current, and both shaders compiled in it. A linked
	// program keeps its shaders, so they are released here either way.
	unsafe {
		let program = glCreateProgram();
		glAttachShader(program, vertex);
		glAttachShader(program, fragment);
		glLinkProgram(program);
		glDeleteShader(vertex);
		glDeleteShader(fragment);
		let mut linked: GLint = 0;
		glGetProgramiv(program, GL_LINK_STATUS, &mut linked);
		if linked == 0 {
			let log = info_log(program, glGetProgramiv, glGetProgramInfoLog);
			glDeleteProgram(program);
			return Err(Error::codec(anyhow::anyhow!(
				"the encoder's input program failed to link: {log}"
			)));
		}
		Ok(program)
	}
}

fn shader(kind: GLenum, source: &CStr) -> Result<GLuint, Error> {
	// SAFETY: the context is current; `source` is NUL-terminated, which a null
	// length array tells GL to rely on.
	unsafe {
		let shader = glCreateShader(kind);
		let sources = [source.as_ptr()];
		glShaderSource(shader, 1, sources.as_ptr(), ptr::null());
		glCompileShader(shader);
		let mut compiled: GLint = 0;
		glGetShaderiv(shader, GL_COMPILE_STATUS, &mut compiled);
		if compiled == 0 {
			let log = info_log(shader, glGetShaderiv, glGetShaderInfoLog);
			glDeleteShader(shader);
			return Err(Error::codec(anyhow::anyhow!(
				"the encoder's input shader failed to compile: {log}"
			)));
		}
		Ok(shader)
	}
}

/// A shader's or program's info log.
///
/// # Safety
///
/// The context must be current and `object` an object of the kind `get` and
/// `read` query.
unsafe fn info_log(
	object: GLuint,
	get: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
	read: unsafe extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut c_char),
) -> String {
	let mut length: GLint = 0;
	// SAFETY: per this function's contract.
	unsafe { get(object, GL_INFO_LOG_LENGTH, &mut length) };
	let mut log = vec![0u8; length.max(1) as usize];
	let mut written: GLsizei = 0;
	// SAFETY: `log` has room for `length` bytes, the size passed.
	unsafe { read(object, length.max(1), &mut written, log.as_mut_ptr().cast()) };
	log.truncate(written.max(0) as usize);
	String::from_utf8_lossy(&log).into_owned()
}

/// The location of the attribute `name` in `program`.
///
/// # Safety
///
/// The context must be current and `program` linked in it.
unsafe fn attribute(program: GLuint, name: &CStr) -> Result<GLuint, Error> {
	// SAFETY: per this function's contract; `name` is NUL-terminated.
	let location = unsafe { glGetAttribLocation(program, name.as_ptr()) };
	GLuint::try_from(location).map_err(|_| {
		Error::codec(anyhow::anyhow!(
			"the encoder's input program has no {} attribute",
			name.to_string_lossy()
		))
	})
}

fn gl_size(length: u32) -> Result<GLsizei, Error> {
	GLsizei::try_from(length).map_err(|_| Error::codec(anyhow::anyhow!("{length} pixels is too large to draw")))
}

/// The pending EGL error, naming the call that raised it.
fn egl(call: &str) -> Error {
	// SAFETY: reads this thread's EGL error state.
	let code = unsafe { eglGetError() };
	Error::codec(anyhow::anyhow!("{call} failed with EGL error {code:#x}"))
}

/// Fail with the pending GL error, if any, naming what was being done.
fn gl(what: &str) -> Result<(), Error> {
	// SAFETY: reads the current context's error state.
	match unsafe { glGetError() } {
		GL_NO_ERROR => Ok(()),
		code => Err(Error::codec(anyhow::anyhow!("failed to {what}: GL error {code:#x}"))),
	}
}
