#!/usr/bin/env python3
"""Generate the README mascot, docs/images/jiraiya.svg.

The kanji 油 (abura, oil) brushed in sumi ink on a hanging scroll, for the
toad magic of Jiraiya in Jiraiya Goketsu Monogatari and the toad oil
(gama no abura) of Japanese folklore, with a toad, clouds and a rising sun in
ukiyo-e style. Every element is opaque on a transparent background, so the
image reads on both light and dark pages.

The brush strokes are outlined from centre lines with a varying width rather
than taken from a font, so the SVG needs no font and carries no font licence.

    python3 scripts/mascot.py docs/images/jiraiya.svg
"""
import math
import sys


def catmull(points, steps=14):
    """Catmull-Rom through (x, y, w) points; returns dense (x, y, w)."""
    pts = [points[0]] + points + [points[-1]]
    out = []
    for i in range(1, len(pts) - 2):
        p0, p1, p2, p3 = pts[i - 1], pts[i], pts[i + 1], pts[i + 2]
        for s in range(steps):
            t = s / steps
            t2, t3 = t * t, t * t * t
            out.append(tuple(
                0.5 * (2 * p1[k] + (-p0[k] + p2[k]) * t
                       + (2 * p0[k] - 5 * p1[k] + 4 * p2[k] - p3[k]) * t2
                       + (-p0[k] + 3 * p1[k] - 3 * p2[k] + p3[k]) * t3)
                for k in range(3)))
    out.append(points[-1])
    return out


def stroke(points, sx=1.0, ox=0.0, oy=0.0):
    """Outline a brush stroke with round ends as an SVG path."""
    d = catmull(points)
    left, right = [], []
    n = len(d)
    for i, (x, y, w) in enumerate(d):
        a = d[max(i - 1, 0)]
        b = d[min(i + 1, n - 1)]
        dx, dy = b[0] - a[0], b[1] - a[1]
        ln = math.hypot(dx, dy) or 1.0
        nx, ny = -dy / ln, dx / ln
        h = max(w, 0.15) / 2
        left.append((x + nx * h, y + ny * h))
        right.append((x - nx * h, y - ny * h))

    def tr(p):
        return f"{ox + p[0] * sx:.1f},{oy + p[1] * sx:.1f}"

    def cap(i, j, sign):
        # Semicircle around d[i], bulging along the direction d[j] -> d[i].
        x, y, w = d[i]
        dx, dy = x - d[j][0], y - d[j][1]
        ln = math.hypot(dx, dy) or 1.0
        fx, fy = dx / ln, dy / ln
        nx, ny = -fy * sign, fx * sign
        h = max(w, 0.15) / 2
        return [(x + h * (nx * math.cos(a) + fx * math.sin(a)),
                 y + h * (ny * math.cos(a) + fy * math.sin(a)))
                for a in (math.pi * k / 8 for k in range(1, 8))]

    ring = left + cap(n - 1, n - 2, 1) + right[::-1] + cap(0, 1, 1)
    return "M" + "L".join(tr(p) for p in ring) + "Z"


# 油 in a 0..100 box: (x, y, brush width).
ABURA = [
    # 氵 top dot
    [(9, 13, 2), (13, 15, 7), (18, 19, 10), (22, 24, 9), (23, 26, 6)],
    # 氵 middle dot
    [(5, 39, 2), (9, 41, 7), (15, 45, 10), (19, 50, 8), (20, 52, 5)],
    # 氵 rising flick: press low, sweep up-right
    [(7, 82, 8), (10, 86, 11), (14, 86, 10), (20, 76, 7), (26, 66, 4), (31, 58, 0.5)],
    # 由 left vertical
    [(41, 33, 6), (43, 36, 10), (44, 60, 8), (45, 86, 8), (45, 92, 6)],
    # 由 top horizontal turning down (横折), shoulder press at the corner
    [(43, 33, 4), (55, 32, 6), (75, 30, 5), (86, 28, 6), (91, 30, 11),
     (89, 40, 10), (88, 62, 9), (87, 86, 9), (86, 93, 6)],
    # 由 centre vertical, protruding above the box
    [(64, 6, 9), (66, 10, 11), (66, 35, 9), (66, 62, 8), (66, 88, 7)],
    # 由 middle horizontal
    [(46, 61, 3), (56, 61, 5.5), (76, 60, 5), (86, 59, 5)],
    # 由 bottom horizontal
    [(46, 89, 4), (60, 89, 6.5), (78, 88, 6), (86, 87, 5.5)],
]

# じ for the seal, 0..100 box.
JI = [
    [(30, 18, 9), (29, 40, 10), (31, 62, 10), (40, 80, 9), (58, 86, 8), (74, 78, 7)],
    [(62, 16, 7), (68, 28, 6)],
    [(78, 12, 7), (84, 24, 6)],
]


def strokes(spec, scale, ox, oy):
    return "".join(stroke(s, scale, ox, oy) for s in spec)


INK = "#1c1a17"
PAPER = "#f4ead2"
INDIGO = "#2f4f86"
INDIGO_D = "#21365d"
GOLD = "#d7a937"
VERMILION = "#cc4a2b"
WOOD = "#4a2a17"

kanji = strokes(ABURA, 1.52, 177, 150)
ji = strokes(JI, 0.34, 287.5, 343.5)


def spiral(x, y, r, k, turns=1.6):
    """An inward spiral curl starting on the lobe's lower edge."""
    pts = []
    n = 40
    for i in range(n + 1):
        t = i / n
        a = math.pi / 2 + k * 2 * math.pi * turns * t
        rr = r * (1 - 0.82 * t)
        pts.append((x + k * rr * math.cos(a), y + rr * math.sin(a)))
    return "M" + "L".join(f"{px:.1f},{py:.1f}" for px, py in pts)


def cloud_svg(cx, cy, s, flip=False):
    """A ukiyo-e cloud: overlapping lobes, each with a spiral curl."""
    k = -1 if flip else 1
    lobes = [(-48, 10, 20), (-20, -4, 27), (16, -12, 26), (48, 4, 21), (0, 16, 22), (28, 18, 18)]
    body = "".join(
        f'<circle cx="{cx + k * dx * s:.1f}" cy="{cy + dy * s:.1f}" r="{r * s:.1f}"/>'
        for dx, dy, r in lobes)
    curls = " ".join(spiral(cx + k * dx * s, cy + dy * s, r * s * 0.62, k)
                     for dx, dy, r in lobes[:4])
    line = "#46577a"
    return (f'<g fill="#e8edf2" stroke="{line}" stroke-width="{3.2 * s:.1f}">{body}</g>'
            f'<g fill="#e8edf2">{body}</g>'
            f'<path d="{curls}" fill="none" stroke="{line}" stroke-width="{2.2 * s:.1f}" stroke-linecap="round"/>')


svg = f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 480 540" width="480" height="540" role="img" aria-labelledby="title desc">
  <title id="title">jiraiya</title>
  <desc id="desc">The kanji 油 (abura, oil) brushed in sumi ink on Jiraiya's toad-summoning scroll, with a toad, clouds and a rising sun in ukiyo-e style.</desc>
  <defs>
    <filter id="bleed" x="-5%" y="-5%" width="110%" height="110%">
      <feTurbulence type="fractalNoise" baseFrequency="1.1" numOctaves="2" seed="7" result="n"/>
      <feDisplacementMap in="SourceGraphic" in2="n" scale="1.3"/>
    </filter>
    <radialGradient id="sun" cx="50%" cy="50%" r="50%">
      <stop offset="0" stop-color="#e05a34"/>
      <stop offset="1" stop-color="{VERMILION}"/>
    </radialGradient>
    <linearGradient id="roller" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#fbf4e2"/>
      <stop offset="0.45" stop-color="{PAPER}"/>
      <stop offset="1" stop-color="#c9b88f"/>
    </linearGradient>
    <linearGradient id="cap" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#f3d77a"/>
      <stop offset="0.5" stop-color="{GOLD}"/>
      <stop offset="1" stop-color="#8f6a1c"/>
    </linearGradient>
    <pattern id="asanoha" width="24" height="14" patternUnits="userSpaceOnUse">
      <path d="M0,0L12,7L24,0M0,14L12,7L24,14M12,0V14" fill="none" stroke="#3f62a0" stroke-width="0.8"/>
    </pattern>
  </defs>

  <!-- rising sun -->
  <circle cx="250" cy="215" r="168" fill="url(#sun)"/>
  <circle cx="250" cy="215" r="168" fill="none" stroke="#8e2b16" stroke-width="3"/>

  {cloud_svg(92, 250, 1.05)}
  {cloud_svg(408, 112, 0.95, flip=True)}

  <!-- hanging cord -->
  <path d="M196,60L250,16L304,60" fill="none" stroke="{INK}" stroke-width="6.5" stroke-linejoin="round"/>
  <path d="M196,60L250,16L304,60" fill="none" stroke="{GOLD}" stroke-width="3.5" stroke-linejoin="round"/>
  <circle cx="250" cy="16" r="6" fill="{VERMILION}" stroke="{INK}" stroke-width="2"/>

  <!-- mounting -->
  <rect x="150" y="66" width="200" height="370" fill="{INDIGO}" stroke="{INK}" stroke-width="3"/>
  <rect x="150" y="66" width="200" height="370" fill="url(#asanoha)" opacity="0.55"/>
  <rect x="168" y="88" width="164" height="324" fill="{GOLD}" stroke="{INK}" stroke-width="2"/>
  <rect x="168" y="96" width="164" height="308" fill="{PAPER}" stroke="{INK}" stroke-width="1.5"/>

  <!-- the kanji 油 -->
  <g fill="{INK}" filter="url(#bleed)">
    <path d="{kanji}"/>
  </g>

  <!-- seal: じ for Jiraiya -->
  <g transform="rotate(-3 304 360)">
    <rect x="285" y="341" width="38" height="38" rx="4" fill="{VERMILION}"/>
    <rect x="288.5" y="344.5" width="31" height="31" rx="2" fill="none" stroke="{PAPER}" stroke-width="1.6"/>
    <path d="{ji}" fill="{PAPER}"/>
  </g>

  <!-- top roller -->
  <rect x="138" y="48" width="224" height="22" rx="4" fill="{WOOD}" stroke="{INK}" stroke-width="3"/>
  <rect x="142" y="52" width="216" height="5" rx="2" fill="#8a5a34"/>
  <circle cx="196" cy="59" r="4.5" fill="{GOLD}" stroke="{INK}" stroke-width="1.5"/>
  <circle cx="304" cy="59" r="4.5" fill="{GOLD}" stroke="{INK}" stroke-width="1.5"/>

  <!-- bottom roller: rolled paper and gold-capped rod -->
  <rect x="144" y="430" width="212" height="30" rx="8" fill="url(#roller)" stroke="{INK}" stroke-width="3"/>
  <rect x="120" y="436" width="26" height="18" rx="4" fill="url(#cap)" stroke="{INK}" stroke-width="2.5"/>
  <rect x="354" y="436" width="26" height="18" rx="4" fill="url(#cap)" stroke="{INK}" stroke-width="2.5"/>
  <rect x="146" y="440" width="208" height="10" fill="{WOOD}" opacity="0.18"/>

  <!-- toad (gama), Jiraiya's familiar -->
  <g stroke="{INK}" stroke-linejoin="round" stroke-linecap="round">
    <!-- haunches -->
    <path d="M40,508C24,486 34,450 66,448C88,448 98,476 92,508Z" fill="#6e7b30" stroke-width="3.5"/>
    <path d="M210,508C226,486 216,450 184,448C162,448 152,476 158,508Z" fill="#6e7b30" stroke-width="3.5"/>
    <!-- hind feet -->
    <path d="M36,508C28,512 26,520 34,522L74,522C80,516 76,508 68,508Z" fill="#6e7b30" stroke-width="3"/>
    <path d="M214,508C222,512 224,520 216,522L176,522C170,516 174,508 182,508Z" fill="#6e7b30" stroke-width="3"/>
    <!-- body -->
    <path d="M54,500C40,460 66,418 125,416C184,418 210,460 196,500C184,518 66,518 54,500Z" fill="#8c9c40" stroke-width="3.5"/>
    <!-- belly -->
    <path d="M90,508C86,486 102,472 125,472C148,472 164,486 160,508C146,516 104,516 90,508Z" fill="#e8dcaa" stroke-width="2.5"/>
    <path d="M104,488C112,484 138,484 146,488M100,498C110,494 140,494 150,498" fill="none" stroke="#b9a970" stroke-width="2"/>
    <!-- parotoid glands and warts -->
    <path d="M60,452C64,438 80,436 84,446" fill="none" stroke-width="2.5"/>
    <path d="M190,452C186,438 170,436 166,446" fill="none" stroke-width="2.5"/>
    <g fill="#5d6a26" stroke="none">
      <circle cx="68" cy="472" r="5"/><circle cx="182" cy="472" r="5"/>
      <circle cx="62" cy="490" r="3.5"/><circle cx="188" cy="490" r="3.5"/>
      <circle cx="76" cy="458" r="3"/><circle cx="174" cy="458" r="3"/>
      <circle cx="112" cy="440" r="3"/><circle cx="138" cy="440" r="3"/><circle cx="125" cy="446" r="2.5"/>
      <circle cx="56" cy="474" r="2.5"/><circle cx="194" cy="474" r="2.5"/>
    </g>
    <!-- front legs, planted beside the belly -->
    <path d="M80,470C74,486 76,500 82,512" fill="none" stroke-width="9"/>
    <path d="M80,470C74,486 76,500 82,512" fill="none" stroke="#8c9c40" stroke-width="4"/>
    <path d="M170,470C176,486 174,500 168,512" fill="none" stroke-width="9"/>
    <path d="M170,470C176,486 174,500 168,512" fill="none" stroke="#8c9c40" stroke-width="4"/>
    <g fill="#8c9c40" stroke-width="2.5">
      <ellipse cx="70" cy="518" rx="7" ry="4.5"/><ellipse cx="83" cy="520" rx="7" ry="4.5"/><ellipse cx="96" cy="518" rx="7" ry="4.5"/>
      <ellipse cx="154" cy="518" rx="7" ry="4.5"/><ellipse cx="167" cy="520" rx="7" ry="4.5"/><ellipse cx="180" cy="518" rx="7" ry="4.5"/>
    </g>
    <!-- eyes -->
    <circle cx="94" cy="422" r="17" fill="#8c9c40" stroke-width="3.5"/>
    <circle cx="156" cy="422" r="17" fill="#8c9c40" stroke-width="3.5"/>
    <circle cx="94" cy="421" r="11" fill="{GOLD}" stroke-width="2"/>
    <circle cx="156" cy="421" r="11" fill="{GOLD}" stroke-width="2"/>
    <rect x="85" y="418" width="18" height="6" rx="3" fill="{INK}" stroke="none"/>
    <rect x="147" y="418" width="18" height="6" rx="3" fill="{INK}" stroke="none"/>
    <circle cx="90" cy="416" r="2.2" fill="#fff" stroke="none"/>
    <circle cx="152" cy="416" r="2.2" fill="#fff" stroke="none"/>
    <path d="M78,410C86,402 102,402 110,410M140,410C148,402 164,402 172,410" fill="none" stroke-width="3"/>
    <!-- mouth -->
    <path d="M72,450C96,466 154,466 178,450" fill="none" stroke-width="3.5"/>
    <path d="M70,446L74,452M180,446L176,452" fill="none" stroke-width="3"/>
  </g>
</svg>
'''

out = sys.argv[1]
with open(out, "w") as f:
    f.write(svg)
