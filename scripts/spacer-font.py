#!/usr/bin/env nix
#! nix shell --impure --expr ``with import (builtins.getFlake "nixpkgs") {}; python3.withPackages (p: [ p.fonttools ])`` --command python3
from fontTools.fontBuilder import FontBuilder
from fontTools.ttLib.tables._g_l_y_f import Glyph

FIRST, STEPS, COUNT = 0x10F000, 32, 2048
EM = 256
ASCENT, DESCENT = EM, EM * 3 // 10

blanks = [f"blank{n}" for n in range(COUNT)]
# On Linux gpui loads no font without an 'm'.
glyphs = [".notdef", "m", *blanks]
widths = {".notdef": EM, "m": EM} | {name: n * EM // STEPS for n, name in enumerate(blanks)}

font = FontBuilder(EM, isTTF=True)
font.setupGlyphOrder(glyphs)
font.setupCharacterMap({ord("m"): "m"} | {FIRST + n: name for n, name in enumerate(blanks)})
font.setupGlyf({name: Glyph() for name in glyphs})
font.setupHorizontalMetrics({name: (width, 0) for name, width in widths.items()})
font.setupHorizontalHeader(ascent=ASCENT, descent=-DESCENT)
font.setupNameTable(
    {
        "familyName": "Dirigent Spacer",
        "styleName": "Regular",
        "uniqueFontIdentifier": "Dirigent Spacer",
        "fullName": "Dirigent Spacer",
        "version": "Version 1.0",
        "psName": "DirigentSpacer-Regular",
    }
)
font.setupOS2(sTypoAscender=ASCENT, sTypoDescender=-DESCENT, usWinAscent=ASCENT, usWinDescent=DESCENT)
font.setupPost(keepGlyphNames=False)
font.setupHead(unitsPerEm=EM, created=0, modified=0)
font.font.recalcTimestamp = False
font.save("dirigent_desktop/assets/spacer.ttf")
