'use strict'

const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const { describe, it } = require('node:test')

// The binding loads its native library on first use, so the declaration check below runs
// even where the library is not built.
const rustyprint = () => require('..')

// Returns the members declared in each exported interface of a TypeScript declaration file,
// as a map from interface name to a map from member name to its declared type. Comments are
// removed first, so a commented-out member is not a member.
function interfaceMembers (source) {
  const code = source.replace(/\/\*[\s\S]*?\*\//g, '').replace(/\/\/[^\n]*/g, '')
  const interfaces = new Map()
  const head = /export\s+interface\s+(\w+)[^{]*\{/g
  let match
  while ((match = head.exec(code)) !== null) {
    let depth = 1
    let i = head.lastIndex
    let member = ''
    const members = new Map()
    for (; i < code.length && depth > 0; i++) {
      const c = code[i]
      if (c === '{' || c === '(' || c === '[') depth++
      if (c === '}' || c === ')' || c === ']') depth--
      if (depth === 1 && (c === '\n' || c === ';')) {
        const decl = /^\s*(\w+)(\??)\s*:\s*(.+?)\s*$/.exec(member)
        if (decl) members.set(decl[1], `${decl[2]}${decl[3]}`)
        member = ''
      } else if (depth >= 1) {
        member += c
      }
    }
    interfaces.set(match[1], members)
  }
  return interfaces
}

const RECT_HTML =
  "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>"

const GRAD_HTML =
  "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>" +
  "<stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>" +
  "</linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>"

describe('SVG limits and svgVectorOnly', () => {
  it('enforces max_svg_bytes through limits forwarding', () => {
    const output = rustyprint().renderSync(RECT_HTML, { limits: { maxSvgBytes: 40 } })
    assert.equal(output.pdf.subarray(0, 5).toString('latin1'), '%PDF-')
    assert.equal(output.warnings.length, 1, JSON.stringify(output.warnings))
    assert.ok(output.warnings[0].includes('max_svg_bytes'), JSON.stringify(output.warnings))
  })

  it('enforces svg_vector_only through options forwarding', () => {
    const output = rustyprint().renderSync(GRAD_HTML, { svgVectorOnly: true })
    assert.equal(output.pdf.subarray(0, 5).toString('latin1'), '%PDF-')
    assert.equal(output.warnings.length, 1, JSON.stringify(output.warnings))
    assert.ok(output.warnings[0].includes('svg_vector_only'), JSON.stringify(output.warnings))
  })

  it('declares every SVG option in index.d.ts', () => {
    const dts = fs.readFileSync(path.join(__dirname, '..', 'index.d.ts'), 'utf8')
    const interfaces = interfaceMembers(dts)
    const limits = interfaces.get('Limits')
    const options = interfaces.get('RenderOptions')
    assert.ok(limits && options, 'index.d.ts declares the Limits and RenderOptions interfaces')
    for (const name of [
      'maxSvgBytes',
      'maxSvgDepth',
      'maxSvgElements',
      'maxSvgUseElements',
      'maxSvgPathSegments',
      'maxSvgGlyphs',
      'maxSvgPixels'
    ]) {
      assert.equal(limits.get(name), '?number', `Limits declares ${name}?: number`)
      assert.ok(!options.has(name), `${name} is declared in Limits only, not in RenderOptions`)
    }
    assert.equal(options.get('svgVectorOnly'), '?boolean', 'RenderOptions declares svgVectorOnly?: boolean')
    assert.ok(!limits.has('svgVectorOnly'), 'svgVectorOnly is a top-level option, not a limit')
    assert.equal(options.get('limits'), '?Limits', 'RenderOptions declares limits?: Limits')
  })
})
