using System.Linq;
using Xunit;

namespace Rustyprint.Tests;

public class SvgOptionsTests
{
    private const string GradHtml =
        "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>" +
        "<stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>" +
        "</linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>";

    [Fact]
    public void Svg_limits_and_svg_vector_only_change_render_behaviour()
    {
        var cases = new (string Expected, string Html, RenderOptions Options)[]
        {
            (
                "max_svg_bytes",
                "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
                new RenderOptions { Limits = new RenderLimits { MaxSvgBytes = 40 } }
            ),
            (
                "max_svg_depth",
                "<svg width='20' height='20'><g><rect width='20' height='20' fill='#d02020'/></g></svg><p>ok</p>",
                new RenderOptions { Limits = new RenderLimits { MaxSvgDepth = 2 } }
            ),
            (
                "max_svg_elements",
                "<svg width='20' height='20'><g/><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
                new RenderOptions { Limits = new RenderLimits { MaxSvgElements = 2 } }
            ),
            (
                "max_svg_use_elements",
                "<svg width='20' height='20'><defs><rect id='r' width='10' height='10' fill='#d02020'/></defs><use href='#r'/><use href='#r'/></svg><p>ok</p>",
                new RenderOptions { Limits = new RenderLimits { MaxSvgUseElements = 1 } }
            ),
            (
                "max_svg_path_segments",
                "<svg width='20' height='20'><path d='M0 0 L10 0 L10 10 L0 10 Z' fill='#d02020'/></svg><p>ok</p>",
                new RenderOptions { Limits = new RenderLimits { MaxSvgPathSegments = 3 } }
            ),
            (
                "max_svg_glyphs",
                "<svg width='80' height='20'><text x='2' y='15' font-size='12'>Hello</text></svg><p>ok</p>",
                new RenderOptions { Limits = new RenderLimits { MaxSvgGlyphs = 3 } }
            ),
            (
                "max_svg_pixels",
                GradHtml,
                new RenderOptions { Limits = new RenderLimits { MaxSvgPixels = 100 } }
            ),
            (
                "svg_vector_only",
                GradHtml,
                new RenderOptions { SvgVectorOnly = true }
            ),
        };

        foreach (var (expected, html, options) in cases)
        {
            var output = PdfRenderer.Render(html, options);
            Assert.True(Repo.IsPdf(output.Pdf), expected);
            Assert.Single(output.Warnings);
            Assert.Contains(expected, output.Warnings[0]);
        }
    }
}
