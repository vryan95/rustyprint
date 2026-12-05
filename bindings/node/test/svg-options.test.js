'use strict'

const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const { describe, it } = require('node:test')
const rustyprint = require('..')

const RECT_HTML =
  "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>"

const GRAD_HTML =
  "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>" +
  "<stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>" +
  "</linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>"

describe('SVG limits and svgVectorOnly', () => {
  it('enforces max_svg_bytes through limits forwarding', () => {
    const output = rustyprint.renderSync(RECT_HTML, { limits: { maxSvgBytes: 40 } })
    assert.equal(output.pdf.subarray(0, 5).toString('latin1'), '%PDF-')
    assert.equal(output.warnings.length, 1, JSON.stringify(output.warnings))
    assert.ok(output.warnings[0].includes('max_svg_bytes'), JSON.stringify(output.warnings))
  })

  it('enforces svg_vector_only through options forwarding', () => {
    const output = rustyprint.renderSync(GRAD_HTML, { svgVectorOnly: true })
    assert.equal(output.pdf.subarray(0, 5).toString('latin1'), '%PDF-')
    assert.equal(output.warnings.length, 1, JSON.stringify(output.warnings))
    assert.ok(output.warnings[0].includes('svg_vector_only'), JSON.stringify(output.warnings))
  })

  it('declares every SVG option in index.d.ts', () => {
    const dts = fs.readFileSync(path.join(__dirname, '..', 'index.d.ts'), 'utf8')
    for (const decl of [
      'maxSvgBytes?: number',
      'maxSvgDepth?: number',
      'maxSvgElements?: number',
      'maxSvgUseElements?: number',
      'maxSvgPathSegments?: number',
      'maxSvgGlyphs?: number',
      'maxSvgPixels?: number',
      'svgVectorOnly?: boolean'
    ]) {
      assert.ok(dts.includes(decl), `missing TypeScript declaration: ${decl}`)
    }
  })
})
