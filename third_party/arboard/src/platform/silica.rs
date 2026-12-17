/*
SPDX-License-Identifier: Apache-2.0 OR MIT

Copyright 2026 The Arboard contributors

The project to which this file belongs is licensed under either of
the Apache 2.0 or the MIT license at the licensee's choice. The terms
and conditions of the chosen license apply to this file.
*/

//! Silica: the compositor gives the clipboard to the window with input focus,
//! through that window's surface (`silica_sdk::clipboard`). It holds one
//! payload, offered under every type name it can be read as.

use std::{
	borrow::Cow,
	marker::PhantomData,
	path::{Path, PathBuf},
	sync::Arc,
};

use percent_encoding::{percent_decode_str, percent_encode, AsciiSet, CONTROLS};
use silica_sdk::clipboard::{focused, Clipboard as Window};

#[cfg(feature = "image-data")]
use crate::ImageData;
use crate::Error;

const TEXT: &str = "text/plain;charset=utf-8";
const PLAIN: &str = "text/plain";
const HTML: &str = "text/html";
#[cfg(feature = "image-data")]
const PNG: &str = "image/png";
const FILES: &str = "text/uri-list";

/// What a path keeps as it is in a `file:` address.
const PATH: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'%').add(b'<').add(b'>').add(b'?').add(b'`');

fn window() -> Result<Arc<dyn Window>, Error> {
	focused().ok_or(Error::ClipboardNotSupported)
}

fn offer(types: &[&str], payload: &[u8]) -> Result<(), Error> {
	if window()?.offer(types, payload) {
		Ok(())
	} else {
		Err(Error::unknown("the compositor did not take it: the window is not focused, or it is too long"))
	}
}

/// What the clipboard holds as the first of `types` it has.
fn read(types: &[&str]) -> Result<Vec<u8>, Error> {
	let window = window()?;
	let held = window.types().ok_or(Error::ContentNotAvailable)?;
	let held = types.iter().find(|t| held.iter().any(|h| h == *t)).ok_or(Error::ContentNotAvailable)?;
	window.read(held).ok_or(Error::ContentNotAvailable)
}

fn text(types: &[&str]) -> Result<String, Error> {
	String::from_utf8(read(types)?).map_err(|_| Error::ConversionFailure)
}

pub(crate) struct Clipboard;

impl Clipboard {
	pub(crate) fn new() -> Result<Self, Error> {
		Ok(Self)
	}
}

pub(crate) struct Get<'clipboard>(PhantomData<&'clipboard mut Clipboard>);

impl<'clipboard> Get<'clipboard> {
	pub(crate) fn new(_: &'clipboard mut Clipboard) -> Self {
		Self(PhantomData)
	}

	pub(crate) fn text(self) -> Result<String, Error> {
		text(&[TEXT, PLAIN])
	}

	pub(crate) fn html(self) -> Result<String, Error> {
		text(&[HTML])
	}

	#[cfg(feature = "image-data")]
	pub(crate) fn image(self) -> Result<ImageData<'static>, Error> {
		let image = image::load_from_memory_with_format(&read(&[PNG])?, image::ImageFormat::Png)
			.map_err(|_| Error::ConversionFailure)?
			.into_rgba8();
		let (width, height) = image.dimensions();
		Ok(ImageData {
			width: width as usize,
			height: height as usize,
			bytes: image.into_raw().into(),
		})
	}

	pub(crate) fn file_list(self) -> Result<Vec<PathBuf>, Error> {
		Ok(text(&[FILES])?
			.lines()
			.filter_map(|line| line.trim().strip_prefix("file://"))
			.filter_map(|path| percent_decode_str(path).decode_utf8().ok())
			.map(|path| PathBuf::from(path.into_owned()))
			.collect())
	}
}

pub(crate) struct Set<'clipboard>(PhantomData<&'clipboard mut Clipboard>);

impl<'clipboard> Set<'clipboard> {
	pub(crate) fn new(_: &'clipboard mut Clipboard) -> Self {
		Self(PhantomData)
	}

	pub(crate) fn text(self, data: Cow<'_, str>) -> Result<(), Error> {
		offer(&[TEXT, PLAIN], data.as_bytes())
	}

	/// One payload cannot be both markup and its plain text. Given both, the
	/// plain text is what every program can paste.
	pub(crate) fn html(self, html: Cow<'_, str>, alt: Option<Cow<'_, str>>) -> Result<(), Error> {
		match alt {
			Some(alt) => self.text(alt),
			None => offer(&[HTML], html.as_bytes()),
		}
	}

	#[cfg(feature = "image-data")]
	pub(crate) fn image(self, image: ImageData<'_>) -> Result<(), Error> {
		use image::ImageEncoder as _;
		let mut png = Vec::new();
		image::codecs::png::PngEncoder::new(&mut png)
			.write_image(
				&image.bytes,
				image.width as u32,
				image.height as u32,
				image::ExtendedColorType::Rgba8,
			)
			.map_err(|_| Error::ConversionFailure)?;
		offer(&[PNG], &png)
	}

	pub(crate) fn file_list(self, file_list: &[impl AsRef<Path>]) -> Result<(), Error> {
		let mut list = String::new();
		for path in file_list {
			let path = path.as_ref().canonicalize().map_err(|_| Error::ConversionFailure)?;
			let path = path.to_str().ok_or(Error::ConversionFailure)?;
			list.push_str("file://");
			list.extend(percent_encode(path.as_bytes(), PATH));
			list.push_str("\r\n");
		}
		offer(&[FILES], list.as_bytes())
	}
}

pub(crate) struct Clear<'clipboard>(PhantomData<&'clipboard mut Clipboard>);

impl<'clipboard> Clear<'clipboard> {
	pub(crate) fn new(_: &'clipboard mut Clipboard) -> Self {
		Self(PhantomData)
	}

	pub(crate) fn clear(self) -> Result<(), Error> {
		offer(&[TEXT, PLAIN], b"")
	}
}
