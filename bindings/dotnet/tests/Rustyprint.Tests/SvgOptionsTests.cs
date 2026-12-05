using System.Text.Json.Nodes;
using Xunit;

namespace Rustyprint.Tests;

public class SvgOptionsTests
{
    private const string RectHtml =
        "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>";

    private const string GradHtml =
        "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>" +
        "<stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>" +
        "</linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>";

    public static TheoryData<string, RenderOptions, string> SerializedSvgOptions => new()
    {
        { "max_svg_bytes", new RenderOptions { Limits = new RenderLimits { MaxSvgBytes = 40 } }, """{"limits":{"max_svg_bytes":40}}""" },
        { "max_svg_depth", new RenderOptions { Limits = new RenderLimits { MaxSvgDepth = 2 } }, """{"limits":{"max_svg_depth":2}}""" },
        { "max_svg_elements", new RenderOptions { Limits = new RenderLimits { MaxSvgElements = 2 } }, """{"limits":{"max_svg_elements":2}}""" },
        { "max_svg_use_elements", new RenderOptions { Limits = new RenderLimits { MaxSvgUseElements = 1 } }, """{"limits":{"max_svg_use_elements":1}}""" },
        { "max_svg_path_segments", new RenderOptions { Limits = new RenderLimits { MaxSvgPathSegments = 3 } }, """{"limits":{"max_svg_path_segments":3}}""" },
        { "max_svg_glyphs", new RenderOptions { Limits = new RenderLimits { MaxSvgGlyphs = 3 } }, """{"limits":{"max_svg_glyphs":3}}""" },
        { "max_svg_pixels", new RenderOptions { Limits = new RenderLimits { MaxSvgPixels = 100 } }, """{"limits":{"max_svg_pixels":100}}""" },
        { "svg_vector_only", new RenderOptions { SvgVectorOnly = true }, """{"svg_vector_only":true}""" },
    };

    [Theory]
    [MemberData(nameof(SerializedSvgOptions))]
    public void Svg_option_serializes_expected_json_field_and_value(string name, RenderOptions options, string expectedJson)
    {
        var actual = JsonNode.Parse(options.ToJson());
        var expected = JsonNode.Parse(expectedJson);
        Assert.True(JsonNode.DeepEquals(expected, actual), $"{name}: got {options.ToJson()}, expected {expectedJson}");
    }

    [Fact]
    public void Svg_limit_and_svg_vector_only_change_render_behaviour()
    {
        var limitOutput = PdfRenderer.Render(RectHtml, new RenderOptions { Limits = new RenderLimits { MaxSvgBytes = 40 } });
        Assert.True(Repo.IsPdf(limitOutput.Pdf), "max_svg_bytes");
        Assert.Single(limitOutput.Warnings);
        Assert.Contains("max_svg_bytes", limitOutput.Warnings[0]);

        var strictOutput = PdfRenderer.Render(GradHtml, new RenderOptions { SvgVectorOnly = true });
        Assert.True(Repo.IsPdf(strictOutput.Pdf), "svg_vector_only");
        Assert.Single(strictOutput.Warnings);
        Assert.Contains("svg_vector_only", strictOutput.Warnings[0]);
    }
}
