"""The inputs the documentation samples leave to the reader.

`just py samples` type-checks every Python sample in the docs after this file, so a
sample that names a missing symbol or passes the wrong arguments fails. Never executed.
"""

import asyncio

opus_init_bytes: bytes
payload: bytes
pts: int
rgba: bytes
viewer_done: asyncio.Event
