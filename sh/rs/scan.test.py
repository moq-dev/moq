"""Unit tests for sh/rs/scan.py: what each ratchet counts, and that every one is enforced."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "sh/rs/scan.py"
sys.path.insert(0, str(SCRIPT.parent))

import scan  # noqa: E402
from spawn import code, strip_inline_tests  # noqa: E402


def body(text: str) -> str:
    return f"fn f() {{ {text} }}\n"


def versions(raw: str) -> int:
    text = strip_inline_tests(code(raw))
    return scan.version_branches(text, raw, scan.Branches(text))


def errors(raw: str) -> int:
    text = strip_inline_tests(code(raw))
    return scan.error_branches(text, scan.Branches(text), raw)


class CountTest(unittest.TestCase):
    def check(self, count, cases: dict[str, int]):
        for text, expected in cases.items():
            with self.subTest(text):
                self.assertEqual(count(text), expected)

    def test_version_branches(self):
        self.check(
            versions,
            {
                body("if v == moq_net::Version::Lite07 {}"): 1,
                body("if moq_net::Version::Lite07 != v {}"): 1,
                body("if v == Some(&qmux::Version::QMux01) {}"): 1,
                body("matches!(v, moq_net::Version::Lite06 | moq_net::Version::Lite07)"): 2,
                body("match v { moq_net::ietf::Draft::V18 => a(), _ => b() }"): 1,
                "use moq_net::Version;\n" + body("if let Version::Lite07 = v {}"): 1,
                "use moq_net::Version as Wire;\n" + body("if v == Wire::Lite07 {}"): 1,
                "use moq_net::{self as net, Session};\n" + body("if v == net::Version::Lite07 {}"): 1,
                body('if name == "moq-lite-07" {}'): 1,
                body('if "moq-transport-18" != name {}'): 1,
                body('match name { "moq-lite-06" | "moq-lite-07" => a(), _ => b() }'): 2,
                body('matches!(name, Some("moq-lite-07"))'): 1,
                body('if alpn == b"moq-lite-07" {}'): 1,
                body('if br"moq-lite-07" == alpn {}'): 1,
                body('if alpn.starts_with("moq-lite-") || alpn.starts_with(b"moq-transport-") {}'): 2,
                body("if v.is_lite() {}"): 1,
                body("versions.iter().any(moq_net::Version::is_lite)"): 1,
                # Reporting, passing, listing, and asking for a capability.
                body('tracing::info!(version = "moq-lite-07", %v);'): 0,
                body('println!("{}", moq_net::Version::Lite07);'): 0,
                body("connect(moq_net::Version::Lite07)"): 0,
                body("let versions = [qmux::Version::QMux02];"): 0,
                body('match kind { Kind::Lite => "moq-lite-07", _ => "moq-transport-18" }'): 0,
                body("match kind { Kind::Lite => moq_net::Version::Lite07 }"): 0,
                body("if v.has_request_path() {}"): 0,
                # Another protocol's version.
                "use http::Version;\n" + body("if v == Version::HTTP_2 {}"): 0,
                body("match v { crate::Version::V1 => a() }"): 0,
                # Comments, other strings, and tests.
                body('// if v == moq_net::Version::Lite07 or name == "moq-lite-07"\n'): 0,
                body('if name == "moq-lite" {}'): 0,
                "#[cfg(test)]\nmod tests { " + body('if name == "moq-lite-07" {}') + "}": 0,
            },
        )

    def test_error_branches(self):
        own = "impl Error {{ fn f(&self) -> bool {{ {} }} }}\n"
        self.check(
            errors,
            {
                body("match e { Error::Closed => a(), Error::Reset(_) | Error::Gone { .. } => b(), _ => c() }"): 3,
                body("match e { A => { x() } Error::Closed => {} }"): 1,
                body("match e { A => match f { Error::Again => 1, _ => 2 }, Error::Bad => 3 }"): 2,
                body("matches!(e, Err(moq_net::Error::Stream(moq_net::StreamError::Cancel)))"): 2,
                body("if let Err(crate::Error::Closed) = r {}"): 1,
                body("while let Err(Error::Again) = r() {}"): 1,
                body("let Err(Error::Closed) = r else { return };"): 1,
                body("if e == StreamError::Cancel {}"): 1,
                body("if SessionError::Code(3) != e {}"): 1,
                own.format("matches!(self, Self::Closed)"): 1,
                "impl From<Error> for StreamError { fn from(e: Error) { match e { Error::Again => Self::Bad } } }": 0,
                (
                    "impl From<Error> for StreamError { fn from(e: Error) { "
                    "match e { Error::Again => Self::Bad } } "
                    "fn debt(&self) -> bool { true } }"
                ): 1,
                "impl<T> PushError<T> { fn f(self) -> T { match self { Self::Full(t) => t } } }": 1,
                # Building, returning, and passing errors.
                body("return Err(Error::Closed);"): 0,
                body("let e = Error::Closed;"): 0,
                body("match state { State::Closed => Err(Error::Closed), _ if fail(Error::Gone) => a() }"): 0,
                body("r.map_err(Error::Io)?; x.ok_or(Error::Closed)?;"): 0,
                body("if let Err(e) = r { return Err(e); }"): 0,
                body("let r = Error::from(e) == f;"): 0,
                own.format("let e = Self::Closed; true"): 0,
                # `Self` in another type's impl, a constant, and printing.
                "impl State { fn f(&self) -> bool { matches!(self, Self::Closed) } }": 0,
                body("match id { RequestError::ID => a() }"): 0,
                "impl fmt::Display for Error { fn fmt(&self) { match self { Self::Again => w(), Error::Bad => 0 }}}": 0,
                # Comments, strings, and tests.
                body('match s { "Error::Closed" => a() /* Error::Closed => */ }'): 0,
                "#[cfg(test)]\nmod tests { " + body("matches!(e, Error::Closed)") + "}": 0,
            },
        )

    def test_error_boundaries(self):
        branch = "match e { FooError::Bar => a(), _ => b() }"
        edge = "// scan:allow(error-branch, edge): maps it\n"

        def convert(trait: str, name: str = "from") -> str:
            return f"impl {trait} {{ fn {name}(e: FooError) -> Self {{ {branch} }} }}"

        self.check(
            errors,
            {
                body(branch): 1,
                # A conversion to an error, status, or code, unless its impl holds other code.
                convert("From<FooError> for MyError"): 0,
                convert("From<&FooError> for http::StatusCode"): 0,
                convert("TryFrom<PushError<T>> for crate::Error", "try_from"): 0,
                convert("From<FooError> for bool"): 1,
                convert("From<FooError> for Verdict"): 1,
                convert("Other<FooError> for MyError"): 1,
                convert("From<FooError> for MyError", "from_debt"): 1,
                "impl MyError { fn to_code(&self) -> u32 { match self { Self::Bad => 1 } } }": 1,
                # Each kind, before each kind of scope.
                "// scan:allow(error-branch, wire): maps it\n" + body(branch): 0,
                "// scan:allow(error-branch, api): maps it\n/// Docs.\npub(crate) const " + body(branch): 0,
                body("// scan:allow(error-branch, test): checks it\n" + branch): 0,
                body(edge + "if let Err(FooError::Bar) = e {}"): 0,
                body(edge + "if let FooError::Bar { a, .. } | FooError::Baz { a } = e && a {}"): 0,
                body(edge + "let FooError::Bar = e else { return };"): 0,
                body(edge + "let bad = e == FooError::Bar;"): 0,
                body(edge + "matches!(e, FooError::Bar)"): 0,
                # The first expression on the next line, whatever leads up to it.
                body(edge + "Poll::Ready(" + branch + ")"): 0,
                body(edge + "g().map_err(|e| " + branch + ")?;"): 0,
                # Past any attributes on it.
                edge + '#[inline]\n#[cfg(any(a, b))] #[expect(x::y, reason = "why]")]\n' + body(branch): 0,
                body(edge + "#[allow(unused)]\n" + branch): 0,
                body(edge + "#[allow(unused)]\nlet bad = e == FooError::Bar;"): 0,
                edge + "#[inline]\n" + body(branch) + body(branch): 1,
                # A marker covers nothing past its scope.
                edge + body(branch) + body(branch): 1,
                body(edge + branch + branch): 1,
                body(edge + "if let FooError::Bar = e { " + branch + " }"): 1,
                body(edge + "let FooError::Bar = e else { return }; " + branch): 1,
                body(edge + "matches!(e, FooError::Bar) || e == FooError::Baz"): 1,
                body("if x &&\n" + edge + "let FooError::Bar = e { " + branch + " }"): 1,
                # A new function beside a marked one still counts.
                "impl FooError { " + edge + "fn a(&self) { matches!(self, Self::Bar) } "
                "fn is_closed(&self) -> bool { matches!(self, Self::Closed) } }": 1,
                # Text that only quotes a marker.
                body('let s = "// scan:allow(error-branch, debt)";'): 0,
            },
        )

    def test_error_markers_refused(self):
        branch = "match e { FooError::Bar => a(), _ => b() }"
        used = body(branch)
        for text, error in {
            "// scan:allow(error-branch, debt): why\n" + used: "kind `debt` is not one of",
            "// scan:allow(error-branch, edge):\n" + used: "needs a reason",
            "// scan:allow(error-branch, edge)\n" + used: "must read",
            "// scan:allow(error-branch): why\n" + used: "must read",
            "// scan:allow(error-branch, edge): why\nimpl FooError { " + used + " }": "must sit right before",
            "// scan:allow(error-branch, edge): why\nmod a { " + used + " }": "must sit right before",
            # Only a pure mapping is covered whole.
            **{
                f"// scan:allow(error-branch, edge): why\n{sig} {{ {work} {branch} }}": "more than map"
                for sig, work in (
                    ("async fn f()", ""),
                    ("fn f(&mut self)", ""),
                    ("fn f(buf: &'a mut B)", ""),
                    ("fn f()", "g()?;"),
                    ("fn f()", "ready!(g());"),
                    ("fn f()", "loop { g() }"),
                    ("fn f()", "s.lock().g();"),
                    ("fn f()", "tx.try_send(v);"),
                )
            },
            "trait T {\n// scan:allow(error-branch, edge): why\nfn a(); }" + used: "without a body",
            "// scan:allow(error-branch, edge): why\nfn a() {}\n" + used: "unused",
            # A pattern on something other than an error, or a site already exempt, needs no marker.
            "// scan:allow(error-branch, edge): why\n" + body("match v { Some(_) => a(), None => b() }"): "unused",
            "// scan:allow(error-branch, edge): why\n" + body("Err(FooError::Bar)"): "unused",
            "impl From<A> for FooError {\n// scan:allow(error-branch, edge): why\nfn from() { "
            + branch
            + " } }": "unused",
            # A marker on test code reaches no code after it.
            "#[cfg(test)]\nmod test {\n// scan:allow(error-branch, edge): why\nfn a() {}\n}\n" + used: "unused",
            "// scan:allow(error-branch, edge): why\n#[inline]\n#[cfg(test)]\nfn a() {}\n" + used: "unused",
            # An attribute doesn't widen what a marker may cover.
            "// scan:allow(error-branch, edge): why\n#[a]\nimpl FooError { " + used + " }": "must sit right before",
            "// scan:allow(error-branch, edge): why\n#[inline]\nasync " + used: "more than map",
        }.items():
            with self.subTest(text), self.assertRaisesRegex(scan.MarkerError, "line \\d+: .*" + error):
                errors(text)

    def test_tokio_sync(self):
        self.check(
            lambda raw: scan.tokio_sync(code(raw)),
            {
                "use tokio::sync::mpsc;\n" + body("mpsc::channel(1)"): 1,
                "use tokio::{sync::{mpsc, watch}, time};\n": 2,
                "use tokio::sync;\n": 1,
                body("tokio::sync::oneshot::channel(); ::tokio::sync::Notify::new()"): 2,
                body("tokio::select! { _ = a => {} }"): 1,
                "use tokio::select;\n" + body("select! { _ = a => {} }"): 1,
                body("futures::select! { _ = a => {} }"): 1,
                "use std::sync::mpsc;\nuse tokio::time;\n": 0,
                "use crate::tokio_sync::mpsc;\n" + body("select(a, b)"): 0,
                body('// tokio::sync::mpsc and select!\nlog("tokio::sync select!")'): 0,
            },
        )

    def test_size_budgets(self):
        self.check(
            lambda raw: scan.size_budgets(code(raw)),
            {
                body("assert!(size_of::<T>() <= 64);"): 1,
                body("assert!(std::mem::size_of::<Foo<u8>>() == 0x40, );"): 1,
                body("assert!(a && size_of::<T>() < 128 * 1024 && b);"): 1,
                body("assert!(size_of::<T>() as u64 <= 64u64)"): 1,
                body("assert!(64 >= mem::size_of::<T>());"): 1,
                body("assert!(size_of_val(&x) == 8);"): 1,
                body("assert_eq!(size_of::<T>(), 24);"): 1,
                body("debug_assert_eq!(size_of::<T>(), 24); const_assert_eq!(size_of::<T>(), 24);"): 2,
                body('assert_eq!(24, size_of::<T>(), "why");'): 1,
                "const _: () = assert!(size_of::<T>() == 16);\n": 1,
                body("let size = std::mem::size_of::<T>(); assert!(size <= 56);"): 1,
                body("{ let n = size_of::<T>(); f(n); } assert!(n == 4);"): 0,
                body("let n = size_of::<T>(); assert!(x.n == 4);"): 0,
                body("assert!(size_of::<T>() == 0);"): 0,
                body("assert_eq!(size_of::<T>(), 0);"): 0,
                body("assert!(size_of::<A>() == size_of::<B>());"): 0,
                body("assert_eq!(size_of::<A>(), size_of::<B>());"): 0,
                body("assert!(size_of::<T>() <= 2 * size_of::<usize>());"): 0,
                body("assert!(size_of::<T>() <= MAX);"): 0,
                body("assert!(align_of::<T>() == 8);"): 0,
                body("assert!(len * size_of::<T>() <= 800);"): 0,
                body("assert!(data.len() / size_of::<f32>() < 960);"): 0,
                body("// size_of::<T>() == 8\n"): 0,
            },
        )

    def test_host_time(self):
        self.check(
            lambda raw: scan.host_time(code(raw)),
            {
                body("kio::clock::host_time();"): 1,
                body("clock::host_time();"): 1,
                "use kio::clock::host_time as wall; " + body("wall();"): 1,
                body("kio::clock::now();"): 0,
                body('// kio::clock::host_time();\nlog("host_time");'): 0,
            },
        )

    def test_reqwest_clients(self):
        self.check(
            lambda raw: scan.reqwest_clients(code(raw), raw),
            {
                body("reqwest::Client::new().get(url).send();"): 1,
                body("reqwest::Client::builder().connect_timeout(T).build();"): 1,
                body("ClientBuilder::new().build();"): 1,
                body("reqwest::ClientBuilder::new().timeout(T).build();"): 0,
                "use reqwest::Client as Http; " + body("Http::new();"): 1,
                body("reqwest::Client::builder().user_agent(a.timeout()).build();"): 1,
                body("reqwest::Client::builder().build()?.get(url).timeout(T);"): 1,
                body("f(reqwest::get(url), other.timeout(T));"): 1,
                body("reqwest::Client::builder().timeout_hint(T).build();"): 1,
                body("reqwest::Client::builder().timeout (T).build();"): 0,
                body("reqwest::Client::builder().connect_timeout(T).timeout(T).build();"): 0,
                body("reqwest::get(url).await;"): 1,
                body("reqwest::Client::default().get(url).send();"): 1,
                "use reqwest::Client as Http; " + body("Http::default();"): 1,
                body("reqwest::ClientBuilder::default().build();"): 1,
                body("reqwest::ClientBuilder::default().connect_timeout(T).build()?.get(url).timeout(T);"): 1,
                body("reqwest::ClientBuilder::default().timeout(T).build();"): 0,
                body("limits::Client::default();"): 0,
                body("// scan:allow(reqwest-client): caller deadline\nlet c = reqwest::Client::builder().build();"): 0,
                body("// scan:allow(reqwest-client): caller deadline\nreqwest::get(a); reqwest::get(b);"): 1,
                body("// scan:allow(reqwest-client): caller deadline\nlet c =\n\treqwest::Client::new();"): 0,
                body(
                    "// scan:allow(reqwest-client): caller deadline\n#[allow(x)]\nlet c = f(\na,\nreqwest::get(b));"
                ): 0,
                body("reqwest::Client::builder().layer::<A<B>>(l).timeout(T).build();"): 0,
                body("reqwest::Client::builder().layer::<fn(A) -> B>(l).timeout::<D>(T).build();"): 0,
                body("reqwest::Client::builder().layer::<A>(l).build();"): 1,
                "use reqwest::ClientBuilder as Http; " + body("Http::new().build();"): 1,
                "use reqwest::ClientBuilder as Http; " + body("Http::default().timeout(T).build();"): 0,
                "use reqwest::{self as http, get}; " + body("http::Client::new(); http::get(a); get(b);"): 3,
                "use reqwest::get as fetch; " + body("fetch::<&str>(a); self.fetch(a); cache::fetch(a);"): 1,
                "use reqwest::*; " + body("Client::new(); ClientBuilder::new().build(); get(a);"): 3,
                "use reqwest::Client; " + body("moq_rtsp::Client::new();"): 0,
                "use cache::get; " + body("get(a);"): 0,
                body('let s = "// scan:allow(reqwest-client): reason";\nreqwest::get(url);'): 1,
            },
        )

    def test_reqwest_marker_must_cover_one_untimed_call(self):
        for statement in (
            "other(); reqwest::get(url);",
            "reqwest::Client::builder().timeout(T);",
            "other();",
            # Past the statement, in a block it opens, in another field, and after test code.
            "other();\nreqwest::get(url);",
            "let c = async {\nreqwest::get(url)\n};",
            "a: b,\nc: reqwest::get(url),",
            "#[allow(x)]\n#[cfg(test)]\nlet a = b;\nreqwest::get(url);",
        ):
            raw = body("// scan:allow(reqwest-client): caller deadline\n" + statement)
            with self.subTest(statement), self.assertRaisesRegex(scan.MarkerError, "line 1: .*unused"):
                scan.reqwest_clients(strip_inline_tests(code(raw)), raw)
        raw = body("// scan:allow(reqwest-client):  \nreqwest::get(url);")
        with self.assertRaisesRegex(scan.MarkerError, "reason"):
            scan.reqwest_clients(code(raw), raw)

    def test_pin_in_kio_wait(self):
        self.check(
            lambda raw: scan.pin_in_kio_wait(code(raw)),
            {
                body("kio::wait(|_| { pin!(future); });"): 1,
                body("kio::wait_until(|_| { std::pin::pin!(future); });"): 1,
                body("kio::wait(move |w| kio::wait(|_| pin !(f)));"): 1,
                body("kio::wait(|_| { pin! (a); pin![b]; pin!{c}; pin!\n{d} });"): 4,
                body("kio::wait(|_| Poll::Ready(pin != 0));"): 0,
                body("kio::wait(|_| poll()); pin!(future);"): 0,
                body("pin!(future); kio::wait(|_| poll());"): 0,
                body("kio::wait(|_| poll());"): 0,
                "use kio::wait; " + body("wait(|_| { pin!(f); });"): 1,
                "use kio::{Waiter, wait, wait_until}; " + body("wait(|_| pin!(f)); wait_until::<A>(|_| pin!(f));"): 2,
                "use kio::wait as park; " + body("park(|_| pin!(f)); wait(|_| pin!(f));"): 1,
                "use kio::*; " + body("wait(|_| pin!(f));"): 1,
                "use kio as k; " + body("k::wait(|_| pin!(f));"): 1,
                "use kio::wait; " + body("child.wait(pin!(f)); other::wait(pin!(f));"): 0,
                "use other::wait; " + body("wait(pin!(f));"): 0,
                body("wait(pin!(f));"): 0,
            },
        )


# One hit for every ratchet, in library code.
HITS = {
    "spawn": "tokio::spawn(work());",
    "interval": "kio::clock::interval(PERIOD);",
    "version-branch": "if v.is_lite() {}",
    "error-branch": "matches!(e, Error::Closed);",
    "tokio-sync": "tokio::sync::Notify::new();",
    "size-of": "assert!(size_of::<T>() <= 64);",
    "host-time": "kio::clock::host_time();",
    "reqwest-client": "reqwest::Client::new();",
    "pin-in-kio-wait": "kio::wait(|_| { pin!(future); });",
}


class ScanTest(unittest.TestCase):
    def setUp(self):
        temporary = ROOT / ".tmp"
        temporary.mkdir(exist_ok=True)
        self.dir = tempfile.TemporaryDirectory(dir=temporary)
        self.addCleanup(self.dir.cleanup)
        self.root = Path(self.dir.name)
        for name in HITS:
            self.write(f"sh/rs/{name}.allow", "")
        self.library("lib", "pub fn f() {}\n")

    def write(self, path: str, text: str):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text)

    def library(self, name: str, text: str):
        self.write(f"rs/{name}/Cargo.toml", "")
        self.write(f"rs/{name}/src/lib.rs", text)

    def run_script(self, *args):
        return subprocess.run(
            [sys.executable, SCRIPT, "--root", self.root, *args], capture_output=True, text=True, check=False
        )

    def listed(self, name: str) -> list[str]:
        self.assertEqual(self.run_script("--write").returncode, 0)
        lines = (self.root / f"sh/rs/{name}.allow").read_text().splitlines()
        return [line for line in lines if not line.startswith("#")]

    def test_repo_passes(self):
        result = subprocess.run([sys.executable, SCRIPT], cwd=ROOT, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_every_ratchet_is_enforced(self):
        self.assertEqual(set(HITS), set(scan.RATCHETS))
        self.assertEqual(self.run_script().returncode, 0)
        for name, hit in HITS.items():
            with self.subTest(name):
                listed_file = "rs/lib/src/lib.rs"
                self.library("lib", body(hit))
                noun = scan.RATCHETS[name].noun
                why = "debt: why" if name == "error-branch" else "why"
                for listed, error in {
                    "": f"1 {noun}, 0 allowed",
                    f"{listed_file} 1": "listed without a reason",
                    f"{listed_file} 2 {why}": f"1 {noun}, 2 listed: lower its count",
                    f"{listed_file} 1 {why}": None,
                }.items():
                    self.write(f"sh/rs/{name}.allow", listed + "\n")
                    result = self.run_script()
                    self.assertEqual(result.returncode, 1 if error else 0, result.stderr)
                    self.assertIn(error or "", result.stderr)
                self.assertEqual(self.listed(name), [f"{listed_file} 1 {why}"])
                self.write(f"sh/rs/{name}.allow", "")

    def test_error_branch_lists_debt_only(self):
        self.library("lib", body("if e == FooError::Bar {}"))
        for kind in ("edge", "wire", "api", "test"):
            self.write("sh/rs/error-branch.allow", f"rs/lib/src/lib.rs 1 {kind}: why\n")
            result = self.run_script()
            self.assertEqual(result.returncode, 1)
            self.assertIn("only `debt:` is listed", result.stderr)
        self.write("sh/rs/error-branch.allow", "rs/lib/src/lib.rs 1 debt: why\n")
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_marker_errors_name_their_file(self):
        self.library("lib", "// scan:allow(error-branch, edge): why\n" + body("a()"))
        for args in ((), ("--write",)):
            result = self.run_script(*args)
            self.assertEqual(result.returncode, 1)
            self.assertIn("rs/lib/src/lib.rs: line 1: scan:allow is unused", result.stderr)

    def test_scopes(self):
        hits = body(" ".join(HITS.values()))
        self.library("moq-net", hits)
        self.library("moq-wire-lite", hits)
        self.library("qmux", hits)
        self.write("rs/lib/src/main.rs", hits)
        self.write("rs/lib/src/tests.rs", hits)
        self.write("rs/lib/target/debug/out.rs", hits)
        protocol = [f"rs/{name}/src/lib.rs 1" for name in ("moq-net", "moq-wire-lite", "qmux")]
        self.assertEqual(self.listed("version-branch"), ["rs/lib/src/main.rs 1"])
        self.assertEqual(self.listed("error-branch"), ["rs/lib/src/main.rs 1", *protocol])
        self.assertEqual(self.listed("tokio-sync"), protocol)
        # Struct sizes are asserted in tests too.
        self.assertEqual(self.listed("size-of"), ["rs/lib/src/main.rs 1", "rs/lib/src/tests.rs 1", *protocol])

    def test_binary_and_test_boundaries(self):
        hits = body(" ".join(HITS.values()))
        self.write("rs/tool/Cargo.toml", "")
        self.write("rs/tool/src/main.rs", hits + "#[cfg(test)] mod fixtures;\n")
        self.write("rs/tool/src/fixtures.rs", hits)
        self.write("rs/lib/src/bin/sub.rs", hits)
        self.write("rs/lib/src/lib.rs", "#[cfg(test)] " + hits)
        self.write("rs/lib/tests/integration.rs", hits)
        self.write("rs/kio/Cargo.toml", "")
        self.write("rs/kio/src/clock/host.rs", body(HITS["host-time"]))
        self.write("rs/tool/target/debug/out.rs", hits)
        self.write("rs/moq-video/examples/probe.rs", hits)
        counts = scan.counts(self.root)
        binaries = {"rs/tool/src/main.rs": 1, "rs/lib/src/bin/sub.rs": 1}
        for name in ("error-branch", "version-branch", "reqwest-client", "host-time"):
            self.assertEqual(counts[name], binaries)
        self.assertFalse(counts["pin-in-kio-wait"])


if __name__ == "__main__":
    unittest.main()
