use super::hang::CatalogExt;
use super::{Rendition, RenditionConfig, Span};

/// The config a data producer ([`Producer::json_stream`](super::Producer::json_stream) and the
/// like) publishes as its catalog entry.
///
/// Implemented for the [`json::Config`](crate::json::Config) builder, which lists the track in the
/// `json` section. Also implemented for any [`RenditionConfig`] that embeds the data config `D`
/// ([`JsonConfig`](hang::catalog::JsonConfig)) through [`AsMut`], which is how an application lists
/// a data track in its own section beside its own per-track fields; see the [`RenditionConfig`]
/// example.
///
/// The producer sets the embedded config's `mode` and owns the entry: it is written when the
/// producer is created and removed when it drops, unless it finished with an end.
pub trait IntoRendition<E: CatalogExt, D> {
	/// The catalog entry, embedding `D`.
	type Config: RenditionConfig<E> + AsMut<D>;

	/// Build the catalog entry.
	fn into_rendition(self) -> Self::Config;

	/// For a JSON snapshot, whether changes ride as merge-patch deltas; see
	/// [`json::Config::deltas`](crate::json::Config::deltas). Not written into the entry. `true`
	/// unless the config says otherwise.
	fn deltas(&self) -> bool {
		true
	}
}

impl<E: CatalogExt, D, C: RenditionConfig<E> + AsMut<D>> IntoRendition<E, D> for C {
	type Config = C;

	fn into_rendition(self) -> C {
		self
	}
}

/// A data track's catalog entry, owned for the life of its producer.
///
/// Erases the entry's type, so a data producer's own type doesn't depend on which section lists it.
pub(crate) struct Listing {
	rendition: Box<dyn Owned>,
}

/// The parts of a [`Rendition`] a [`Listing`] uses, without its config type.
trait Owned: Send + Sync {
	fn name(&self) -> &str;
	fn finish(
		self: Box<Self>,
		span: Span,
		track: &moq_net::track::Producer,
	) -> crate::Result<Option<crate::catalog::Kept>>;
	fn expire(&self, edge: moq_net::Timestamp);
}

impl<E: CatalogExt, C: RenditionConfig<E>> Owned for Rendition<E, C> {
	fn name(&self) -> &str {
		Rendition::name(self)
	}

	fn finish(
		self: Box<Self>,
		span: Span,
		track: &moq_net::track::Producer,
	) -> crate::Result<Option<crate::catalog::Kept>> {
		let rendition = *self;
		Ok(
			Rendition::finish(rendition, span, track)?.map(|rendition| crate::catalog::Kept {
				_rendition: Some(Box::new(rendition)),
				_track: track.clone(),
			}),
		)
	}

	fn expire(&self, edge: moq_net::Timestamp) {
		Rendition::expire(self, Some(edge));
	}
}

impl Listing {
	/// Publish `config` as the entry `rendition` reserved.
	pub(crate) fn new<E: CatalogExt, C: RenditionConfig<E>>(
		mut rendition: Rendition<E, C>,
		config: C,
	) -> crate::Result<Self> {
		rendition.set(config)?;
		Ok(Self {
			rendition: Box::new(rendition),
		})
	}

	/// The track name, which is also the catalog key.
	pub(crate) fn name(&self) -> &str {
		self.rendition.name()
	}

	/// Drop the finished renditions the catalog no longer keeps now that data reached `edge`.
	pub(crate) fn expire(&self, edge: moq_net::Timestamp) {
		self.rendition.expire(edge);
	}

	/// Hand the finished `track`'s entry to the catalog with the span its application declared, or
	/// retire it when `end` is unknown.
	pub(crate) fn finish(
		self,
		start: Option<moq_net::Timestamp>,
		end: Option<moq_net::Timestamp>,
		track: &moq_net::track::Producer,
	) -> crate::Result<Option<crate::catalog::Kept>> {
		self.rendition.finish(Span { start, end }, track)
	}
}
