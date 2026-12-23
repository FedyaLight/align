"""Path helpers shared by the acceptance scripts."""
from pathlib import Path
from urllib.parse import unquote, urlparse
from urllib.request import url2pathname


def locator_path(value):
    """Local path for a file URL as Align writes it, or a plain path unchanged.

    Handles RFC `file:///D:/...`, Premiere `file://localhost/D%3a/...`, and
    UNC `file://server/share/...` URLs.
    """
    if not value.lower().startswith('file:'):
        return Path(value)
    parsed = urlparse(value)
    if parsed.netloc and parsed.netloc.lower() != 'localhost':
        return Path('//' + parsed.netloc + unquote(parsed.path))
    path = parsed.path
    if len(path) >= 5 and path[0] == '/' and path[1].isalpha() and path[2:5].lower() == '%3a':
        path = path[:2] + ':' + path[5:]
    return Path(url2pathname(path))
