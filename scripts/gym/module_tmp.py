"""One temporary directory per gym test module, removed when its tests finish (#3039).

The gym's tests make scratch directories all over: `tempfile.mkdtemp()` in
the tests, in the code they drive (a pass's scratch directory, a lab's home),
and in the fake tools they start. A test module imports `setUpModule` and
`tearDownModule` from here, and unittest then points `tempfile` and `$TMPDIR`
at one directory for the module's run and removes it afterwards, so a run
leaves nothing in `$TMPDIR`.
"""
import os
import tempfile

_directory = None
_saved_tmpdir = None


def setUpModule():
    global _directory, _saved_tmpdir
    _directory = tempfile.TemporaryDirectory(prefix="rb-gym-test-", ignore_cleanup_errors=True)
    _saved_tmpdir = os.environ.get("TMPDIR")
    tempfile.tempdir = _directory.name
    os.environ["TMPDIR"] = _directory.name


def tearDownModule():
    tempfile.tempdir = None
    if _saved_tmpdir is None:
        os.environ.pop("TMPDIR", None)
    else:
        os.environ["TMPDIR"] = _saved_tmpdir
    _directory.cleanup()
