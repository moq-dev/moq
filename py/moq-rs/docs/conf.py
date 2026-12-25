"""Sphinx configuration for the moq (moq-rs) API reference.

The docs site publishes this reference. The native moq_ffi extension is mocked,
so `just py docs` can render it locally without a Rust build.
"""

import sys
import tomllib
from pathlib import Path

# Autodoc reads the wrapper directly so documentation builds never install its
# mocked native dependency.
_package_root = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(_package_root))

# Pull name/version straight from the wrapper's pyproject so the docs never
# drift from the released metadata.
_pyproject = _package_root / "pyproject.toml"
_meta = tomllib.loads(_pyproject.read_text())["project"]

project = "moq"
author = "moq-dev"
release = _meta["version"]
version = release

extensions = [
    "sphinx.ext.autodoc",
    "sphinx.ext.autosummary",
    "sphinx.ext.napoleon",
    "sphinx.ext.intersphinx",
    "myst_parser",
]

# The wrapper is pure python; its only runtime dependency is the native
# moq_ffi extension. Mock it so autodoc can import `moq` without building the
# Rust crate. The re-exported FFI data types are documented on the Rust side.
autodoc_mock_imports = ["moq_ffi"]

# The re-exported FFI record/enum types (Frame, Catalog, Audio, ...) resolve to
# mocks, which autodoc flags. That is expected here, so silence just that
# category rather than the whole build.
suppress_warnings = ["autodoc.mocked_object"]

autosummary_generate = True
# Each function whose name matches a class apart from case (`catalog`/`Catalog`,
# `retry`/`Retry`) would write a stub that collides on case-insensitive
# filesystems (macOS), so the function's stub gets its own name. `setup` fails
# the build on any pair still left.
autosummary_filename_map = {
    "moq.media.catalog": "moq.media.catalog-function",
    "moq.retry": "moq.retry-function",
}
autodoc_typehints = "description"
autodoc_member_order = "bysource"
napoleon_google_docstring = True
napoleon_numpy_docstring = False

# Keep the Python inventory local so documentation builds remain reproducible and offline.
intersphinx_mapping = {"python": ("https://docs.python.org/3", str(Path(__file__).with_name("objects.inv")))}

templates_path = ["_templates"]
exclude_patterns = ["_build"]

html_theme = "furo"
html_title = "moq"

# A .md landing page next to reStructuredText API stubs.
source_suffix = {".rst": "restructuredtext", ".md": "markdown"}


def _check_stub_names(app):
    """Fail on stubs that differ only by case: they coexist on Linux but overwrite each other on macOS."""
    stubs = {}
    for path in sorted(Path(app.srcdir).rglob("*.rst")):
        stubs.setdefault(path.relative_to(app.srcdir).as_posix().casefold(), []).append(path.name)
    clashes = [names for names in stubs.values() if len(names) > 1]
    if clashes:
        pairs = "; ".join(" and ".join(names) for names in clashes)
        raise RuntimeError(
            f"autosummary stubs collide on a case-insensitive filesystem: {pairs}; add one to autosummary_filename_map"
        )


def setup(app):
    # After autosummary writes its stubs (builder-inited, default priority 500).
    app.connect("builder-inited", _check_stub_names, priority=900)
