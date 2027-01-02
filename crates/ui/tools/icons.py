"""Writes src/icons.rs from the icon fonts of the v3 app, so that every icon
looks as it did there:

    python3 crates/ui/tools/icons.py <pub cache>/hosted/pub.dev > crates/ui/src/icons.rs

It needs fontTools. A name is that of `FluentIcons` in the fluent_ui package;
after `fa:` that of `FontAwesomeIcons` in font_awesome_flutter; after `segoe:`
that of `WindowsIcons` in fluent_ui.
"""
import re, sys
from pathlib import Path
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont

ICONS = """
home toolbox power_apps settings info info_solid installation
back forward up down chevron_up chevron_down chevron_left chevron_right
chrome_close chrome_minimize chrome_full_screen chrome_restore
clear cancel check_mark circle_ring completed completed_solid add remove delete edit save save_as copy undo reset
refresh sync download upload import export open_file open_folder_horizontal open_in_new_window
search search_data filter calendar size_legacy sort_lines more link globe history clock lock
folder folder_open folder_fill folder_search fabric_folder document document_set page file_code code archive
database database_sync picture photo2 cube_shape music_in_collection play pause stop previous next
volume1 volume3 volume_disabled
locale_language auto_deploy_settings process_meta_task processing speed_high game
c_plus_plus queue_advanced custom_activity switch_widget feedback disable_updates
checkbox checkbox_composite expand_all collapse_content multi_select
repair warning error error_badge unknown keyboard_classic touch_pointer system virtual_network
admin accounts power_button plug_connected puzzle favorite_star favorite_star_fill pinned view hide
fa:language fa:network_wired=networkWired fa:microchip fa:circle=solidCircle fa:rss fa:bilibili fa:github fa:chrome fa:edge fa:firefox_browser=firefoxBrowser
fa:qq fa:weixin fa:alipay fa:gamepad fa:question fa:link fa:mobile_screen=mobileScreen fa:envelope fa:file_zipper=fileZipper fa:box
analytics_logo hard_drive video fit_page
fa:star fa:skull fa:bug fa:shapes fa:camera fa:download fa:cash_register=cashRegister fa:chart_simple=chartSimple
fa:car_burst=carBurst fa:person_falling_burst=personFallingBurst fa:id_card=solidIdCard
segoe:chevron_down segoe:check_mark segoe:chrome_minimize segoe:chrome_maximize segoe:chrome_restore segoe:chrome_close
""".split()

packages = Path(sys.argv[1])
fluent = packages / "fluent_ui-4.17.0"
awesome = packages / "font_awesome_flutter-11.0.0/lib"


def table(source, kind):
    """name -> (code point, font)"""
    entry = rf"static const {kind}\s+(\w+)\s*=\s*(?:FaIconData\(\s*)?IconData\(\s*(0x[0-9a-f]+),\s*fontFamily:\s*'(\w+)'"
    return {name: (int(code, 16), font) for name, code, font in re.findall(entry, source.read_text(), re.S)}


tables = {
    "": table(fluent / "lib/src/icons.dart", "IconData"),
    "fa": table(awesome / "font_awesome_flutter.dart", "FaIconData"),
    "segoe": table(next((fluent / "lib").rglob("windows_icons.dart")), "IconData"),
}
fonts = {
    "FluentIcons": TTFont(fluent / "fonts/FluentIcons.ttf"),
    "SegoeIcons": TTFont(fluent / "fonts/SegoeIcons.ttf"),
    "FontAwesomeBrands": TTFont(awesome / "fonts/Font-Awesome-7-Brands-Regular-400.otf"),
    "FontAwesomeSolid": TTFont(awesome / "fonts/Font-Awesome-7-Free-Solid-900.otf"),
    "FontAwesomeRegular": TTFont(awesome / "fonts/Font-Awesome-7-Free-Regular-400.otf"),
}
SIDE = 1024


def outline(code, family):
    """The glyph in a square, as Flutter's `Icon` puts it: the line as high as
    the square, the glyph in the middle of its width."""
    font = fonts[family]
    name = font.getBestCmap()[code]
    glyphs, hhea = font.getGlyphSet(), font["hhea"]
    scale = SIDE / font["head"].unitsPerEm
    height = (hhea.ascent - hhea.descent) * scale
    top = (SIDE - height) / 2
    left = (SIDE - glyphs[name].width * scale) / 2
    pen = SVGPathPen(glyphs, ntos=lambda n: f"{n:.1f}".removesuffix(".0"))
    glyphs[name].draw(TransformPen(pen, (scale, 0, 0, -scale, left, top + hhea.ascent * scale)))
    return pen.getCommands()


print("""//! The v3 app's icons, outlines of the fonts it drew them with: Microsoft's
//! Fluent UI icons and Segoe icons as in fluent_ui 4.17.0, and Font Awesome
//! Free 7 (`FA_`, CC BY 4.0). Written by `tools/icons.py`; change the list there.

use rune::Icon;
""")
missing, names = [], []
for item in ICONS:
    kind, _, item = item.rpartition(":")
    name, _, source = item.partition("=")
    found = tables[kind].get(source or name)
    if not found:
        missing.append(f"{kind}:{name}")
        continue
    name = f"{kind}_{name}" if kind else name
    names.append(name.upper())
    print(f'pub static {name.upper()}: Icon =\n    Icon {{ name: "{name}", view: {SIDE}.0, body: r#"<path fill="currentColor" stroke="currentColor" stroke-width="16" d="{outline(*found)}"/>"# }};')
print(f"/// Plugins name them.\npub static ALL: &[&Icon] = &[{', '.join('&' + name for name in names)}];")
sys.exit(f"not in the fonts: {', '.join(missing)}" if missing else 0)
