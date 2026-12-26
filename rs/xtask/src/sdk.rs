use anyhow::{Result, ensure};
use std::{collections::BTreeMap, fs, process::Command};

#[derive(usage_rs::Args)]
pub(crate) struct Request {
	#[usage(choices("check", "fix", "bench", "doc-samples", "stage", "package"))]
	pub(crate) action: String,
	#[usage(long)]
	pub(crate) lang: Option<String>,
	#[usage(double_dash = "required")]
	pub(crate) args: Vec<String>,
}

impl Request {
	pub(crate) fn run(self) -> Result<()> {
		ensure!(
			self.lang.is_some() || !matches!(self.action.as_str(), "stage" | "package"),
			"{} requires --lang because archive inputs differ by SDK",
			self.action
		);
		let manifest: BTreeMap<String, BTreeMap<String, String>> =
			toml::from_str(&fs::read_to_string("sdk/manifest.toml")?)?;
		let mut ran = false;
		for (lang, recipes) in manifest {
			if self.lang.as_ref().is_some_and(|only| only != &lang) {
				continue;
			}
			if let Some(recipe) = recipes.get(&self.action) {
				crate::run(Command::new("just").args(["sdk", recipe]).args(&self.args))?;
				ran = true;
			}
		}
		ensure!(ran, "unsupported SDK action {} for {:?}", self.action, self.lang);
		Ok(())
	}
}
