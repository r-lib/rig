#!/usr/bin/env python3
# Playful rig logos in the Posit illustration style: a sailboat built from
# flat geometric shapes (triangles, half and quarter circles, striped blocks).
#
#   python3 build.py            all variants
#   python3 build.py 2          only variant 2
#
# Variants 5 and 6 use text from glyphs_data.py; rerun glyphs.py (needs
# fontTools) to regenerate it after changing the text or fonts.
#
# Each variant writes rig-hex-<n>.svg (866 x 1000 hex sticker) and
# rig-mark-<n>.svg (512 x 512 icon, the boat without text). The mark is a
# square crop of the same scene, so the two always match.
import math, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import glyphs_data as G  # text as paths, made by glyphs.py

# Posit palette (tokens from the Posit design system)
BLUE = "#447099"
BLUE_L = "#A1B7CB"
BLUE_LL = "#D0DBE5"
BLUE_M = "#7394B2"
BLUE_D = "#22384C"
GRAY = "#404041"
ORANGE = "#EE6331"
YELLOW = "#E7B10A"
TEAL = "#419599"
TEAL_L = "#A0CACC"
TEAL_LL = "#CFE4E6"
GREEN = "#72994E"
GREEN_L = "#DBE6D3"
GREEN_L2 = "#B8CCA6"
BURG = "#9A4665"
BURG_L = "#E6D0D8"
BURG_L2 = "#CCA2B2"
YELLOW_L = "#EFDEB9"
ORANGE_L = "#FAD8CB"
SKY = "#E5F0FC"  # Posit blue-tint
GROUND = "#F3F6F8"
WHITE = "#FFFFFF"
TEXT = BLUE_D  # 11:1 on GROUND

W, H = 866, 1000
WL = 580          # waterline
WATER_END = 705   # the waves end here, the text goes below
CROP = (98, 36, 672)  # mark: x, y, size of the square crop of the scene

# "rig" in Open Sans Bold, converted to a path (font units, baseline at 0)
RIG_W = 2712
RIG = ("M784 -1139Q807 -1139 838 -1136Q868 -1134 887 -1130L864 -844Q849 -849 822 -852Q794 -854 774 -854Q715 -854 660 -839Q604 -824 560 -790Q516 -757 490 -702Q465 -648 465 -569V0H160V-1118H391L436 -930H451Q484 -987 534 -1034Q583 -1082 646 -1110Q710 -1139 784 -1139Z"
       "M1395 -1118V0H1090V-1118ZM1243 -1556Q1311 -1556 1360 -1524Q1409 -1493 1409 -1407Q1409 -1322 1360 -1290Q1311 -1257 1243 -1257Q1174 -1257 1126 -1290Q1077 -1322 1077 -1407Q1077 -1493 1126 -1524Q1174 -1556 1243 -1556Z"
       "M2042 492Q1808 492 1684 410Q1561 329 1561 182Q1561 81 1624 13Q1687 -55 1809 -84Q1762 -104 1727 -150Q1692 -195 1692 -246Q1692 -310 1729 -352Q1766 -395 1836 -436Q1748 -474 1696 -558Q1645 -642 1645 -756Q1645 -878 1698 -964Q1752 -1049 1854 -1094Q1957 -1139 2104 -1139Q2135 -1139 2176 -1135Q2217 -1131 2252 -1126Q2286 -1121 2298 -1118H2688V-963L2513 -918Q2537 -881 2549 -839Q2561 -797 2561 -750Q2561 -570 2436 -470Q2310 -369 2087 -369Q2034 -372 1987 -377Q1964 -359 1952 -339Q1940 -319 1940 -297Q1940 -275 1958 -260Q1977 -246 2014 -238Q2052 -231 2108 -231H2298Q2482 -231 2578 -152Q2675 -73 2675 80Q2675 276 2512 384Q2348 492 2042 492Z"
       "M2055 293Q2164 293 2242 272Q2321 252 2363 214Q2405 177 2405 125Q2405 83 2380 58Q2356 34 2306 24Q2257 14 2180 14H2022Q1966 14 1922 32Q1877 50 1851 82Q1825 115 1825 158Q1825 221 1886 257Q1946 293 2055 293Z"
       "M2104 -555Q2190 -555 2230 -608Q2270 -661 2270 -752Q2270 -853 2228 -904Q2187 -954 2104 -954Q2020 -954 1978 -904Q1936 -853 1936 -752Q1936 -661 1978 -608Q2019 -555 2104 -555Z")


def hexpts(inset):
    # hexagon with points at top and bottom; inset perpendicular to the edges
    cx, cy = W / 2, H / 2
    r = H / 2 - inset / math.cos(math.radians(30))
    pts = []
    for k in range(6):
        a = math.radians(90 + 60 * k)
        pts.append((cx + r * math.cos(a), cy - r * math.sin(a)))
    return " ".join(f"{x:.1f},{y:.1f}" for x, y in pts)


def hex_edge_point(t):
    # point at fraction t along the top-right hex edge, from the top vertex
    # to the upper-right vertex (on the outer outline: the border covers it)
    x0, y0, x1, y1 = W / 2, 0, W, H / 4
    return x0 + (x1 - x0) * t, y0 + (y1 - y0) * t


_ids = [0]


def uid(prefix):
    _ids[0] += 1
    return f"{prefix}{_ids[0]}"


# --- shapes -----------------------------------------------------------------

def poly(pts, fill):
    p = " ".join(f"{x:g},{y:g}" for x, y in pts)
    return f'<polygon points="{p}" fill="{fill}"/>'


def circle(cx, cy, r, fill):
    return f'<circle cx="{cx:g}" cy="{cy:g}" r="{r:g}" fill="{fill}"/>'


def rect(x, y, w, h, fill):
    return f'<rect x="{x:g}" y="{y:g}" width="{w:g}" height="{h:g}" fill="{fill}"/>'


def striped_rect(x, y, w, h, fill, stripe, n, sw=None):
    # block with n horizontal stripes, like the striped panel in the
    # Posit illustration
    sw = sw or h / (2 * n + 1) * 0.5
    out = [rect(x, y, w, h, fill)]
    for i in range(n):
        yy = y + h * (i + 1) / (n + 1) - sw / 2
        out.append(rect(x, yy, w, sw, stripe))
    return "\n".join(out)


def group(body, x=0, y=0, s=1, rot=0):
    return (f'<g transform="translate({x:g},{y:g}) rotate({rot:g}) scale({s:g})">'
            f"\n{body}\n</g>")


def scallops(y, r, color, bottom=WATER_END, phase=0, ry=None, x0=-80, x1=W + 80):
    # a band of water whose top edge is a row of half circles
    ry = ry or r * 0.7
    x = x0 - phase
    d = f"M{x:g},{bottom} L{x:g},{y}"
    while x < x1:
        d += f" a{r:g},{ry:g} 0 0 1 {2 * r:g},0"
        x += 2 * r
    d += f" L{x:g},{bottom} Z"
    return f'<path d="{d}" fill="{color}"/>'


def bubbles(pts, color=TEAL_LL):
    return "\n".join(circle(x, y, r, color) for x, y, r in pts)


# --- boat parts, local units: waterline at y=0, mast at x=0 -------------------

def half_hull(w, depth, top, fill, stripe=None, stripe2=None):
    # flat deck, round bottom: half an ellipse
    cid = uid("hull")
    d = (f"M{-w / 2:g},{top} L{w / 2:g},{top} "
         f"A{w / 2:g},{depth:g} 0 0 1 {-w / 2:g},{top} Z")
    out = [f'<clipPath id="{cid}"><path d="{d}"/></clipPath>',
           f'<path d="{d}" fill="{fill}"/>']
    bands = []
    if stripe:
        bands.append(rect(-w / 2, top, w, depth * 0.24, stripe))
    if stripe2:
        bands.append(rect(-w / 2, top + depth * 0.42, w, depth * 0.14, stripe2))
    if bands:
        out.append(f'<g clip-path="url(#{cid})">' + "".join(bands) + "</g>")
    return "\n".join(out)


def trap_hull(w, h, top, fill, stripe=None):
    # trapezoid hull, wider at the deck
    pts = [(-w / 2, top), (w / 2, top), (w / 2 - h * 0.7, top + h), (-w / 2 + h * 0.5, top + h)]
    out = [poly(pts, fill)]
    if stripe:
        sh = h * 0.25
        out.append(poly([(-w / 2, top), (w / 2, top), (w / 2 - sh * 0.7, top + sh),
                         (-w / 2 + sh * 0.5, top + sh)], stripe))
    return "\n".join(out)


def mast(top, bottom, w=12, fill=GRAY):
    return rect(-w / 2, top, w, bottom - top, fill)


def pennant(x, y, length, h, fill):
    # swallowtail flag at the mast top, pointing right
    return poly([(x, y), (x + length, y + h * 0.15), (x + length * 0.75, y + h * 0.5),
                 (x + length, y + h * 0.85), (x, y + h)], fill)


def boat_sloop(colors, detail=True):
    # classic sloop: right triangle mainsail cut into fan panels, jib in front
    c = colors
    out = []
    # jib, slightly different angle than the mainsail
    out.append(poly([(-14, -415), (-12, -72), (-178, -82)], c["jib"]))
    # mainsail: fan of panels from the head of the sail
    A, B, C = (12, -452), (12, -62), (206, -62)
    n = len(c["main"])
    for i, col in enumerate(c["main"]):
        p0 = (B[0] + (C[0] - B[0]) * i / n, B[1])
        p1 = (B[0] + (C[0] - B[0]) * (i + 1) / n, B[1])
        out.append(poly([A, p0, p1], col))
    out.append(mast(-478, -30))
    if detail:
        out.append(pennant(6, -478, 70, 38, c["flag"]))
    out.append(half_hull(350, 92, -42, c["hull"], c.get("stripe"), c.get("stripe2")))
    return "\n".join(out)


def boat_quarter(colors, detail=True):
    # sails as quarter circles, like a filled spinnaker
    c = colors
    out = []
    out.append(f'<path d="M-12,-66 L-12,-300 A234,234 0 0 0 -246,-66 Z" fill="{c["jib"]}"/>')
    out.append(f'<path d="M12,-66 L12,-420 A300,354 0 0 1 312,-66 Z" fill="{c["main"]}"/>')
    # a stripe across the mainsail: smaller quarter ring
    out.append(f'<path d="M12,-66 L12,-250 A172,184 0 0 1 184,-66 Z" fill="{c["main2"]}"/>')
    out.append(f'<path d="M12,-66 L12,-150 A86,84 0 0 1 98,-66 Z" fill="{c["main"]}"/>')
    out.append(mast(-470, -30))
    if detail:
        out.append(pennant(6, -470, 66, 36, c["flag"]))
    out.append(half_hull(380, 96, -46, c["hull"], c.get("stripe"), c.get("stripe2")))
    return "\n".join(out)


# --- the four scenes, in hex coordinates ------------------------------------

def scene_1(detail=True):
    # Patchwork sloop
    out = [
        poly([(60, WL), (400, 150), (400, WL)], BLUE_LL),            # sky triangle
        striped_rect(560, 360, 260, 230, GREEN_L, GREEN_L2, 4, 12),  # striped block
        circle(640, 250, 96, YELLOW),                                # sun
        circle(205, 300, 22, BURG_L2),                               # ball
        scallops(WL - 6, 34, TEAL_L, phase=10),
    ]
    out.append(group(boat_sloop(dict(
        jib=YELLOW, main=[ORANGE, BURG, ORANGE, TEAL], flag=BURG,
        hull=GREEN, stripe=BLUE_D, stripe2=GREEN_L2), detail),
        x=433, y=WL - 34, rot=-3))
    if detail:
        # buoy
        out.append(circle(170, WL + 2, 22, ORANGE))
        out.append(rect(148, WL - 6, 44, 9, WHITE))
    out += [
        scallops(WL + 28, 30, BLUE_M, phase=40),
        scallops(WL + 62, 34, TEAL, phase=0),
        scallops(WL + 96, 30, BLUE, phase=30),
    ]
    if detail:
        out.append(bubbles([(300, WL + 80, 7), (322, WL + 70, 4), (590, WL + 116, 6)]))
    return "\n".join(out)


def scene_2(detail=True):
    # Quarter-circle sails, tilted on a wave, bouncing ball
    out = [
        poly([(866, 140), (866, WL), (470, WL)], BLUE_L),             # sky triangle
        striped_rect(70, 330, 230, 260, GREEN_L, GREEN_L2, 5, 10),
        circle(215, 215, 70, YELLOW),                                 # sun
    ]
    if detail:
        # ball bouncing over the sea: ball and a dotted trail
        out.append(circle(690, 250, 30, GREEN))
        out.append(bubbles([(640, 300, 7), (612, 345, 6), (594, 392, 5)], BURG_L2))
    out.append(scallops(WL - 10, 40, TEAL_L, phase=0))
    out.append(group(boat_quarter(dict(
        jib=TEAL, main=ORANGE, main2=YELLOW, flag=GREEN,
        hull=BURG, stripe=BURG_L2, stripe2=BURG_L2), detail),
        x=410, y=WL - 26, rot=-8))
    out += [
        scallops(WL + 28, 36, BLUE_M, phase=36),
        scallops(WL + 64, 40, BLUE, phase=8),
        scallops(WL + 100, 36, TEAL, phase=40),
    ]
    if detail:
        out.append(bubbles([(240, WL + 90, 7), (690, WL + 80, 6), (712, WL + 66, 4)]))
    return "\n".join(out)


def scene_3(detail=True):
    # Regatta: three boats, staggered on rows of waves
    out = [
        circle(433, 250, 120, YELLOW),
        poly([(40, WL - 40), (230, 260), (230, WL - 40)], BLUE_LL),
        poly([(826, WL - 40), (636, 260), (636, WL - 40)], GREEN_L),
        scallops(WL - 40, 30, TEAL_L, phase=0),
    ]
    out.append(group(boat_sloop(dict(
        jib=TEAL_L, main=[TEAL, BLUE], flag=ORANGE,
        hull=BLUE_D, stripe=TEAL_L), detail), x=195, y=WL - 58, s=0.56, rot=4))
    out.append(group(boat_sloop(dict(
        jib=ORANGE, main=[BURG, BURG_L2, BURG], flag=TEAL,
        hull=BURG, stripe=YELLOW), detail), x=680, y=WL - 50, s=0.56, rot=-5))
    out.append(scallops(WL - 6, 34, BLUE_M, phase=20))
    out.append(group(boat_sloop(dict(
        jib=YELLOW, main=[ORANGE, ORANGE, YELLOW, ORANGE], flag=BURG,
        hull=GREEN, stripe=BLUE_D), detail), x=433, y=WL - 4, s=0.82, rot=-2))
    out += [
        scallops(WL + 40, 30, TEAL, phase=0),
        scallops(WL + 78, 34, BLUE, phase=30),
    ]
    return "\n".join(out)


def scene_4(detail=True):
    # Geometric collage: the boat is a stack of blocks
    out = [
        poly([(866, 120), (866, WL), (380, WL)], BLUE_L),             # sky triangle
        striped_rect(90, 300, 330, 280, GREEN_L, GREEN_L2, 6, 9),     # striped block
        circle(640, 300, 66, TEAL),                                   # ball
        f'<path d="M560,{WL} A190,190 0 0 1 940,{WL} Z" fill="{BLUE_D}"/>',  # half disc
    ]
    # the boat
    b = []
    b.append(poly([(-10, -440), (-10, -80), (-230, -80)], ORANGE))   # main sail, left
    b.append(poly([(-10, -260), (-10, -80), (-120, -80)], YELLOW))   # inset panel
    b.append(poly([(14, -360), (14, -80), (170, -80)], BURG))         # jib, right
    b.append(mast(-470, -40))
    if detail:
        b.append(pennant(6, -470, 64, 34, TEAL))
    b.append(trap_hull(380, 90, -50, GREEN, BLUE_D))
    out.append(group("\n".join(b), x=440, y=WL - 6, rot=3))
    out.append(circle(700, WL + 4, 48, YELLOW))                       # setting ball
    out += [
        rect(-10, WL + 30, W + 20, 26, BLUE_M),
        rect(-10, WL + 56, W + 20, 26, TEAL),
        rect(-10, WL + 82, W + 20, WATER_END - WL - 82, BLUE),
    ]
    if detail:
        out.append(bubbles([(180, WL + 69, 6), (210, WL + 69, 6), (240, WL + 69, 6)], TEAL_LL))
    return "\n".join(out)


def bunting(x0, y0, x1, y1, n, colors, size=30, sag=26):
    # a string of signal-flag triangles hanging from a sagging line
    out = []
    pts = []
    for i in range(n + 1):
        t = i / n
        pts.append((x0 + (x1 - x0) * t, y0 + (y1 - y0) * t + sag * 4 * t * (1 - t)))
    d = "M" + " L".join(f"{x:.1f},{y:.1f}" for x, y in pts)
    out.append(f'<path d="{d}" fill="none" stroke="{GRAY}" stroke-width="3"/>')
    for i in range(n):
        (ax, ay), (bx, by) = pts[i], pts[i + 1]
        mx, my = (ax + bx) / 2, (ay + by) / 2
        # flags hang straight down from the two points of the segment
        out.append(poly([(ax + (bx - ax) * 0.12, ay + (by - ay) * 0.12),
                         (bx - (bx - ax) * 0.12, by - (by - ay) * 0.12),
                         (mx, my + size)], colors[i % len(colors)]))
    return "\n".join(out)


def boat_sloop5(c):
    # sloop for variant 5: like boat_sloop, with a configurable mast colour
    out = [poly([(-14, -415), (-12, -72), (-178, -82)], c["jib"])]
    A, B, C = (12, -452), (12, -62), (206, -62)
    n = len(c["main"])
    for i, col in enumerate(c["main"]):
        p0 = (B[0] + (C[0] - B[0]) * i / n, B[1])
        p1 = (B[0] + (C[0] - B[0]) * (i + 1) / n, B[1])
        out.append(poly([A, p0, p1], col))
    out.append(mast(-478, -30, fill=c.get("mast", GRAY)))
    if c.get("flag"):
        out.append(pennant(6, -478, 70, 38, c["flag"]))
    out.append(half_hull(350, 92, -42, c["hull"], c.get("stripe"), c.get("stripe2")))
    return "\n".join(out)


HEEL = 5  # every boat leans the same way: one wind for the whole race


def lead_boat():
    return boat_sloop5(dict(
        jib=TEAL, main=[ORANGE, BURG, ORANGE, BURG], flag=YELLOW,
        hull=BLUE_D, stripe=YELLOW))


def cloud(x, y, w, fill):
    # flat-bottomed cloud: three bumps (circles) on a rounded bar
    h = w * 0.22
    return "\n".join([
        f'<rect x="{x - w / 2:g}" y="{y - h:g}" width="{w:g}" height="{h:g}" rx="{h / 2:g}" fill="{fill}"/>',
        circle(x - w * 0.2, y - h * 0.9, w * 0.17, fill),
        circle(x + w * 0.05, y - h * 1.3, w * 0.24, fill),
        circle(x + w * 0.27, y - h * 0.8, w * 0.13, fill),
    ])


def gull(x, y, s, fill=BLUE_D):
    # two quarter-circle wings
    r = 18 * s
    return (f'<path d="M{x - 2 * r:g},{y:g} A{r:g},{r:g} 0 0 1 {x:g},{y:g} '
            f'A{r:g},{r:g} 0 0 1 {x + 2 * r:g},{y:g}" fill="none" stroke="{fill}" '
            f'stroke-width="{5 * s:g}" stroke-linecap="round"/>')


def sky_6():
    # a fuller sky for variant 6: light blue, with clouds and gulls
    return [
        rect(-10, -10, W + 20, WL + 10, SKY),
    ]


def sky_6_front():
    return [
        cloud(350, 132, 130, WHITE),
        cloud(110, 330, 110, WHITE),
        cloud(790, 352, 140, WHITE),
        gull(500, 196, 0.9),
        gull(566, 236, 0.65),
        gull(470, 250, 0.5),
    ]


def flag_line():
    # string of flags, both ends tied to the top-right edge of the hex
    # (under the border)
    e0, e1 = hex_edge_point(0.10), hex_edge_point(0.84)
    return bunting(*e0, *e1, 7, [ORANGE, YELLOW, TEAL, BLUE, BURG, GREEN, YELLOW], 34, 92)


def scene_5(detail=True, sky=False, flags=True):
    # Regatta, take two: three boats racing, one per R version. The boats
    # behind are paler, to give the scene depth.
    out = sky_6() if sky else []
    out += [
        # the triangle and the hill go down behind the waves, so they have
        # no straight bottom edge above the first row
        poly([(-20, WL), (300, 190), (300, WL)], BLUE_LL),            # sky triangle
        circle(215, 200, 84, YELLOW),                                   # sun, upper left
        f'<path d="M560,{WL - 40} A200,200 0 0 1 960,{WL - 40} V{WL} H560 Z" fill="{GREEN_L}"/>',  # hill
    ]
    if sky and detail:
        out += sky_6_front()
    if detail and flags:
        out.append(flag_line())
    # thin rows of waves, 16 px apart; each boat sits one row further
    # forward than the one behind it, and the next row covers its hull
    out.append(scallops(WL - 24, 22, TEAL_L, phase=0))
    # third place: far back, pale
    out.append(group(boat_sloop5(dict(
        jib=BLUE_LL, main=[BLUE_L, TEAL_L], hull=BLUE_M, stripe=BLUE_LL,
        mast=BLUE_M, flag=TEAL_L)), x=690, y=WL - 28, s=0.46, rot=HEEL))
    out.append(scallops(WL - 8, 22, BLUE_M, phase=20))
    # second place
    out.append(group(boat_sloop5(dict(
        jib=TEAL_L, main=[BLUE, BLUE_L, BLUE], hull=BURG, stripe=BURG_L2,
        flag=GREEN)), x=545, y=WL - 4, s=0.6, rot=HEEL))
    out.append(scallops(WL + 8, 22, TEAL, phase=6))
    # the leader
    out.append(group(lead_boat(), x=315, y=WL + 14, s=0.86, rot=HEEL))
    # the front rows, down to the end of the water
    cols = [BLUE, TEAL, BLUE_M]
    for i, y in enumerate(range(WL + 24, WATER_END, 16)):
        out.append(scallops(y, 22, cols[i % len(cols)], phase=(i * 14) % 44))
    if detail:
        out.append(bubbles([(170, WL + 96, 6), (190, WL + 86, 4), (640, WL + 112, 6)]))
    return "\n".join(out)


def fish(x, y, r, body, tail, s=1):
    # a fish swimming left: round body, triangle tail, a stripe and an eye
    cid = uid("fish")
    f = [
        poly([(r * 0.7, 0), (r * 1.7, -r * 0.8), (r * 1.7, r * 0.8)], tail),
        f'<clipPath id="{cid}"><circle cx="0" cy="0" r="{r:g}"/></clipPath>',
        circle(0, 0, r, body),
        f'<g clip-path="url(#{cid})">' + rect(r * 0.15, -r, r * 0.35, 2 * r, tail) + "</g>",
        circle(-r * 0.45, -r * 0.2, r * 0.16, GROUND),
    ]
    return group("\n".join(f), x, y, s)


def seaweed(x, y, n, size, colors):
    # a stalk of quarter circles, alternating left and right, growing up
    # from (x, y)
    out = []
    for i in range(n):
        yy = y - i * size
        col = colors[i % len(colors)]
        if i % 2 == 0:
            d = f"M{x:g},{yy:g} L{x:g},{yy - size:g} A{size:g},{size:g} 0 0 0 {x - size:g},{yy:g} Z"
        else:
            d = f"M{x:g},{yy:g} L{x:g},{yy - size:g} A{size:g},{size:g} 0 0 1 {x + size:g},{yy:g} Z"
        out.append(f'<path d="{d}" fill="{col}"/>')
    return "\n".join(out)


def deep_sea(top):
    # under the waves: the sea goes on to the bottom of the hex, darker
    # with depth, with seaweed, fish and bubbles around the word
    out = [
        # the deep water starts right below the front row of waves
        # a scalloped top, like the rows of waves above it
        # one more row of waves, then the dark water, both spaced like the
        # rows above (16 px, zoomed)
        scallops(top, 22 * ZOOM6, BLUE, bottom=H + 10, phase=0),
        scallops(top + 16 * ZOOM6, 22 * ZOOM6, BLUE_D, bottom=H + 10, phase=22 * ZOOM6),
        # seaweed on the lower left, rising from the hex edge
        # (the stalks start outside the hex, so they grow out of its edge)
        seaweed(200, 905, 6, 30, [GREEN, GREEN_L2]),
        seaweed(258, 940, 5, 24, [TEAL, TEAL_L]),
        # sandy bumps on the sea floor
        f'<path d="M260,{H} A90,60 0 0 1 440,{H} Z" fill="{BLUE}"/>',
        f'<path d="M420,{H} A120,70 0 0 1 660,{H} Z" fill="{BLUE_M}"/>',
        # fish on the right, swimming the same way as the boats
        fish(690, 800, 34, ORANGE, YELLOW),
        fish(352, 918, 16, YELLOW, ORANGE),
        fish(766, 760, 16, TEAL_L, TEAL),
        bubbles([(640, 766, 7), (628, 742, 5), (642, 722, 4),
                 (176, 712, 5), (190, 694, 4)], BLUE_L),
    ]
    return "\n".join(out)


ZOOM6 = 1.15  # variant 6 shows the regatta scene 15% bigger and lower


def scene_6(detail=True):
    # the regatta, zoomed in around the top of the hex, so the boats are
    # bigger and the deep sea with the word is shorter
    out = [group(scene_5(detail, sky=True, flags=False), x=W / 2 * (1 - ZOOM6), s=ZOOM6)]
    if detail:
        out.append(flag_line())
        out.append(deep_sea(ZOOM6 * (WL + 56)))
    return "\n".join(out)


def mark_5():
    # small icon: only the leader, bigger, on a few rows of waves
    out = [
        circle(610, 190, 70, YELLOW),
        scallops(WL - 10, 34, TEAL_L, phase=10),
        group(lead_boat(), x=410, y=WL + 26, s=0.92, rot=HEEL),
        scallops(WL + 40, 36, TEAL, phase=0),
        scallops(WL + 84, 40, BLUE, phase=30),
    ]
    return "\n".join(out)


# variant: (scene, border colour, border width, wordmark glyphs, small icon,
#           icon crop)
SCENES = {
    1: (scene_1, BLUE, 36, None, None, None),
    2: (scene_2, ORANGE, 36, None, None, None),
    3: (scene_3, BLUE, 36, None, None, None),
    4: (scene_4, BLUE_D, 36, None, None, None),
    5: (scene_5, BLUE_D, 10, "RIG_OS_LIGHT", mark_5, (110, 40, 640)),
    6: (scene_6, BLUE_D, 0, "RIG_SCP_MED", mark_5, (110, 40, 640)),
}


def hex_svg(n):
    _ids[0] = 0  # same ids whichever variants are built
    scene, border, bw, font, _, _ = SCENES[n]
    if font:
        d, w, upm = getattr(G, font)
        s = (250 if font.startswith("RIG_OS") else 230 if n == 6 else 260) / w
        tx = W / 2 - w * s / 2
        ink = WHITE if n == 6 else TEXT  # 6: the word sits in deep water
        word = f'<path d="{d}" fill="{ink}" transform="translate({tx:.1f},{878 if font.startswith("RIG_OS") else 868 if n == 6 else 860}) scale({s:.5f})"/>'
    else:
        s = 240 / RIG_W
        tx = W / 2 - RIG_W * s / 2
        word = f'<path d="{RIG}" fill="{TEXT}" transform="translate({tx:.1f},868) scale({s:.5f})"/>'
    # border width 0: no border, the scene goes to the edge of the hex
    outline = (f'<polygon points="{hexpts(bw / 2)}" fill="none" stroke="{border}" '
               f'stroke-width="{bw}" stroke-linejoin="round"/>' if bw else "")
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}">
<defs><clipPath id="inner"><polygon points="{hexpts(bw / 2 + 2 if bw else 0)}"/></clipPath></defs>
<polygon points="{hexpts(0)}" fill="{GROUND}"/>
<g clip-path="url(#inner)">
{scene(True)}
</g>
{word}
{outline}
</svg>
'''


MARK_NO_WORD = {5, 6}  # icons drawn without "rig"


def mark_svg(n):
    _ids[0] = 0  # same ids whichever variants are built
    scene, border, _, font, icon, crop = SCENES[n]
    if icon:
        x, y, size = crop
        # "rig" in the top left corner, clear of the rounded corner
        d, w, upm = G.RIG_SCP_MED  # the icons always use Source Code Pro
        ws = 175 / w
        word = (f'<path d="{d}" fill="{TEXT}" transform="translate({x + 88},{y + 162}) '
                f'scale({ws:.5f})"/>')
        if n in MARK_NO_WORD:
            word = ""
        return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="{x} {y} {size} {size}" width="512" height="512">
<defs><clipPath id="sq"><rect x="{x}" y="{y}" width="{size}" height="{size}" rx="{size * 0.2:g}"/></clipPath></defs>
<g clip-path="url(#sq)">
<rect x="{x}" y="{y}" width="{size}" height="{size}" fill="{GROUND}"/>
{icon()}
{word}
</g>
</svg>
'''
    x, y, size = CROP
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="{x} {y} {size} {size}" width="512" height="512">
<defs><clipPath id="sq"><rect x="{x}" y="{y}" width="{size}" height="{size}" rx="{size * 0.2:g}"/></clipPath></defs>
<g clip-path="url(#sq)">
<rect x="{x}" y="{y}" width="{size}" height="{size}" fill="{GROUND}"/>
{scene(False)}
</g>
</svg>
'''


def main():
    which = [int(a) for a in sys.argv[1:]] or sorted(SCENES)
    for n in which:
        for kind, fn in (("hex", hex_svg), ("mark", mark_svg)):
            path = os.path.join(HERE, f"rig-{kind}-{n}.svg")
            with open(path, "w") as f:
                f.write(fn(n))
            print(path)


if __name__ == "__main__":
    main()
