# frozen_string_literal: true

require "spec_helper"

RSpec.describe "SVG limits and svg_vector_only" do
  grad_html = "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>" \
              "<stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>" \
              "</linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>"

  cases = [
    [
      "max_svg_bytes",
      "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
      { limits: { max_svg_bytes: 40 } }
    ],
    [
      "max_svg_depth",
      "<svg width='20' height='20'><g><rect width='20' height='20' fill='#d02020'/></g></svg><p>ok</p>",
      { limits: { max_svg_depth: 2 } }
    ],
    [
      "max_svg_elements",
      "<svg width='20' height='20'><g/><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
      { limits: { max_svg_elements: 2 } }
    ],
    [
      "max_svg_use_elements",
      "<svg width='20' height='20'><defs><rect id='r' width='10' height='10' fill='#d02020'/></defs><use href='#r'/><use href='#r'/></svg><p>ok</p>",
      { limits: { max_svg_use_elements: 1 } }
    ],
    [
      "max_svg_path_segments",
      "<svg width='20' height='20'><path d='M0 0 L10 0 L10 10 L0 10 Z' fill='#d02020'/></svg><p>ok</p>",
      { limits: { max_svg_path_segments: 3 } }
    ],
    [
      "max_svg_glyphs",
      "<svg width='80' height='20'><text x='2' y='15' font-size='12'>Hello</text></svg><p>ok</p>",
      { limits: { max_svg_glyphs: 3 } }
    ],
    [
      "max_svg_pixels",
      grad_html,
      { limits: { max_svg_pixels: 100 } }
    ],
    [
      "svg_vector_only",
      grad_html,
      { svg_vector_only: true }
    ]
  ]

  cases.each do |expected, html, options|
    it "enforces #{expected}" do
      output = Rustyprint.render(html, **options)
      expect(output.pdf).to start_with("%PDF-")
      expect(output.warnings.length).to eq(1)
      expect(output.warnings.first).to include(expected)
    end
  end

  it "rejects wrong types and unknown keys for the SVG options" do
    expect { Rustyprint.render("<p>x</p>", svg_vector_only: "yes") }.to raise_error(Rustyprint::InvalidOptionsError)
    expect { Rustyprint.render("<p>x</p>", limits: { max_svg_bytes: -1 }) }.to raise_error(Rustyprint::InvalidOptionsError)
    expect { Rustyprint.render("<p>x</p>", limits: { max_svg_unknown: 1 }) }.to raise_error(Rustyprint::InvalidOptionsError)
  end
end
