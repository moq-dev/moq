/// Why a [`Player`](crate::Player) gave up.
///
/// A broadcast that ends or fails on the wire is not one: the player waits for the
/// next publisher to serve the path.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// Nothing the catalog offers plays here, or the output it needs cannot open:
	/// another publisher would not change that.
	#[error("{0}")]
	Unplayable(String),
	/// The [`Config`](crate::Config) asks for something no player can do.
	#[error("invalid config: {0}")]
	Config(String),
	/// The path cannot be followed on the origin.
	#[error("cannot follow the broadcast: {0}")]
	Follow(String),
}
