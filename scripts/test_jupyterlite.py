#!/usr/bin/env python3
"""Runs the notebooks of a built JupyterLite site in a headless browser.

Usage: test_jupyterlite.py SITE_DIRECTORY [NOTEBOOK ...]

Exits with an error when a code cell of a notebook shows an error or does not run.
Needs Playwright with Chromium.
"""

import functools
import http.client
import http.server
import json
import re
import sys
import threading
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

TIMEOUT_MS = 480_000

# Where the notebooks download their data. It limits the requests per IP address, and CI runners share
# theirs, so a refused file is taken from SAMPLE_COPIES, which has the same files at the same paths.
SAMPLES = "https://raw.githubusercontent.com/opengeos/data/main"
SAMPLE_COPIES = "https://github.com/opengeos/datasets/releases/download"

STDERR = ".jp-OutputArea-output[data-mime-type='application/vnd.jupyter.stderr']"
# Error output contains this, case-insensitively, in Python and in the browser.
ERROR = "traceback|error"

# True once every code cell has an execution count, or a cell has failed, which stops the run.
FINISHED = """([cells, stderr, error]) => {
    const failed = [...document.querySelectorAll(stderr)]
        .some((e) => new RegExp(error, "i").test(e.innerText));
    const prompts = [...document.querySelectorAll(".jp-CodeCell .jp-InputArea-prompt")];
    const ran = prompts.every((p) => /^\\[\\d+\\]:$/.test(p.innerText.trim()));
    return failed || (prompts.length === cells && ran);
}"""


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    """Serves the site without logging every request."""

    def log_message(self, format, *args):
        """Discards a log message.

        Args:
            format: The message's format.
            *args: The message's arguments.
        """


def code_cells(path):
    """Counts the code cells of a notebook.

    Args:
        path: The notebook's path.

    Returns:
        The number of code cells.
    """
    cells = json.loads(path.read_text(encoding="utf-8"))["cells"]
    return sum(cell["cell_type"] == "code" for cell in cells)


@functools.cache
def sample(url):
    """Downloads a file of the notebooks once for all of them, or its copy when that fails.

    Args:
        url: The file's URL, below SAMPLES.

    Returns:
        The file's bytes; None when neither can be downloaded.
    """
    for source in (url, url.replace(SAMPLES, SAMPLE_COPIES)):
        try:
            with urllib.request.urlopen(source, timeout=60) as response:
                body = response.read()
        except (OSError, http.client.HTTPException) as error:
            print(f"{source}: {error}")
            continue
        if body:
            return body
        print(f"{source}: empty response")
    return None


def serve_sample(route):
    """Answers a notebook's request for a file of SAMPLES.

    Args:
        route: The Playwright route of the request.
    """
    body = sample(route.request.url)
    if body is None:
        route.continue_()  # the notebook reports the server's error
    else:
        route.fulfill(body=body, headers={"Access-Control-Allow-Origin": "*"})


def run_notebook(browser, base_url, name, cells):
    """Runs all the cells of a notebook of the site.

    Args:
        browser: The Playwright browser.
        base_url: The URL of the site.
        name: The notebook's file name.
        cells: The number of code cells of the notebook.

    Returns:
        The text of the errors shown by the notebook; empty when there are none.
    """
    page = browser.new_page(viewport={"width": 1400, "height": 1000})
    page.context.route(f"{SAMPLES}/**", serve_sample)
    page.goto(f"{base_url}/notebooks/index.html?path={name}")
    page.wait_for_selector(".jp-Notebook .jp-CodeCell", timeout=TIMEOUT_MS)
    page.get_by_role("menuitem", name="Run", exact=True).click()
    page.get_by_role("menuitem", name="Run All Cells", exact=True).click()
    page.wait_for_function(FINISHED, arg=[cells, STDERR, ERROR], timeout=TIMEOUT_MS)
    errors = page.locator(STDERR)
    texts = [errors.nth(i).inner_text() for i in range(errors.count())]
    page.close()
    return [text for text in texts if re.search(ERROR, text, re.IGNORECASE)]


def main():
    """Serves the site, runs its notebooks and reports the errors.

    Returns:
        The process's exit status.
    """
    site = Path(sys.argv[1])
    names = sys.argv[2:] or sorted(p.name for p in (site / "files").glob("*.ipynb"))
    if not names:
        print(f"no notebooks in {site / 'files'}")
        return 1
    handler = functools.partial(QuietHandler, directory=site)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base_url = f"http://127.0.0.1:{server.server_port}"
    status = 0
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        for name in names:
            errors = run_notebook(browser, base_url, name, code_cells(site / "files" / name))
            print(f"{name}: {'ok' if not errors else 'FAILED'}")
            for error in errors:
                print(error)
                status = 1
        browser.close()
    return status


if __name__ == "__main__":
    sys.exit(main())
