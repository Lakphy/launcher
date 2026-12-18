"""Backport Ghostty e257bb45 to the two releases used by Launcher.

These releases already restore style and hyperlink ownership after a page
replacement in increaseCapacity. Extract that code as in upstream, then use
it for scrollClear when the old cursor page has been pruned.
"""
from pathlib import Path
import sys

screen = Path(sys.argv[1]) / "src/terminal/Screen.zig"
source = screen.read_text()


def replace(before, after):
    global source
    if source.count(before) != 1:
        raise SystemExit(f"Unexpected Ghostty source in {screen}: {before!r}")
    source = source.replace(before, after)


replace(
    "    const new_node = try self.pages.increaseCapacity(node, adjustment);",
    """    const new_node = try self.pages.increaseCapacity(node, adjustment);
    assert(self.cursor.page_pin.node == new_node);
    self.cursorPageReplaced();
    return new_node;
}

fn cursorPageReplaced(self: *Screen) void {
    const new_node = self.cursor.page_pin.node;""",
)
replace("    self.cursorReload();\n\n    return new_node;", "    self.cursorReload();")
replace(
    "    try self.pages.scrollClear();\n    self.cursorReload();",
    """    const old_node = self.cursor.page_pin.node;
    try self.pages.scrollClear();
    if (self.cursor.page_pin.node != old_node) {
        self.cursor.page_pin.garbage = false;
        self.cursorPageReplaced();
    } else {
        self.cursorReload();
    }""",
)
screen.write_text(source)
