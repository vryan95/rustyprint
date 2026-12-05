'use strict'

const assert = require('node:assert/strict')
const { describe, it } = require('node:test')
const rustyprint = require('..')

const GRAD_HTML =
  "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>" +
  "<stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>" +
  "</linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>"

describe('SVG limits and svgVectorOnly', () => {
  const cases = [
    [
      'max_svg_bytes',
      "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
      { limits: { maxSvgBytes: 40 } }
    ],
    [
      'max_svg_depth',
      "<svg width='20' height='20'><g><rect width='20' height='20' fill='#d02020'/></g></svg><p>ok</p>",
      { limits: { maxSvgDepth: 2 } }
    ],
    [
      'max_svg_elements',
      "<svg width='20' height='20'><g/><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
      { limits: { maxSvgElements: 2 } }
    ],
    [
      'max_svg_use_elements',
      "<svg width='20' height='20'><defs><rect id='r' width='10' height='10' fill='#d02020'/></defs><use href='#r'/><use href='#r'/></svg><p>ok</p>",
      { limits: { maxSvgUseElements: 1 } }
    ],
    [
      'max_svg_path_segments',
      "<svg width='20' height='20'><path d='M0 0 L10 0 L10 10 L0 10 Z' fill='#d02020'/></svg><p>ok</p>",
      { limits: { maxSvgPathSegments: 3 } }
    ],
    [
      'max_svg_glyphs',
      "<svg width='80' height='20'><text x='2' y='15' font-size='12'>Hello</text></svg><p>ok</p>",
      { limits: { maxSvgGlyphs: 3 } }
    ],
    [
      'max_svg_pixels',
      GRAD_HTML,
      { limits: { maxSvgPixels: 100 } }
    ],
    [
      'svg_vector_only',
      GRAD_HTML,
      { svgVectorOnly: true }
    ]
  ]

  for (const [expected, html, options] of cases) {
    it(`enforces ${expected}`, () => {
      const output = rustyprint.renderSync(html, options)
      assert.equal(output.pdf.subarray(0, 5).toString('latin1'), '%PDF-')
      assert.equal(output.warnings.length, 1, JSON.stringify(output.warnings))
      assert.ok(output.warnings[0].includes(expected), JSON.stringify(output.warnings))
    })
  }
})
