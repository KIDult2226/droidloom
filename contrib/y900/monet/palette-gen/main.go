// Generate Android framework tonal-palette resources that match the Dux/DMS
// Matugen scheme. DMS generates its own palette in-process (material/dynamic
// from dux-go); this helper mirrors core/internal/matugen/spec.go so the
// framework's system_accent1/2/3 and system_neutral1/2 resources use the same
// hue, chroma and tone curve as dms-colors.json.
//
// Output is the <item> lines of an OverlayManagerService fabricated overlay:
//
//	<item target="color/system_accent1_0" value="0xffffffff" />
//
// Usage:
//
//	droidloom-monet-palette --seed '#d89133' --scheme scheme-tonal-spot \
//	    --spec dms --contrast 0
package main

import (
	"flag"
	"fmt"
	"os"
	"strings"

	"github.com/duxlabs-dev/dux-go/material/color"
	"github.com/duxlabs-dev/dux-go/material/dynamic"
	"github.com/duxlabs-dev/dux-go/material/palettes"
)

var schemeVariants = map[string]dynamic.Variant{
	"scheme-tonal-spot":  dynamic.VariantTonalSpot,
	"scheme-vibrant":     dynamic.VariantVibrant,
	"scheme-content":     dynamic.VariantContent,
	"scheme-expressive":  dynamic.VariantExpressive,
	"scheme-fidelity":    dynamic.VariantFidelity,
	"scheme-fruit-salad": dynamic.VariantFruitSalad,
	"scheme-monochrome":  dynamic.VariantMonochrome,
	"scheme-neutral":     dynamic.VariantNeutral,
	"scheme-rainbow":     dynamic.VariantRainbow,
}

var dmsPalettes = map[dynamic.Variant]struct {
	rules                        dynamic.Variant
	primary, secondary, tertiary float64
}{
	dynamic.VariantTonalSpot:  {dynamic.VariantVibrant, 40, 28, 36},
	dynamic.VariantExpressive: {dynamic.VariantTonalSpot, 48, 40, 48},
	dynamic.VariantNeutral:    {dynamic.VariantNeutral, 20, 12, 28},
}

func specSupportsScheme(schemeType string) bool {
	switch schemeVariants[schemeType] {
	case dynamic.VariantTonalSpot, dynamic.VariantVibrant, dynamic.VariantExpressive, dynamic.VariantNeutral:
		return true
	default:
		return false
	}
}

func newDMSScheme(seed color.Hct, variant dynamic.Variant, contrast float64, dark bool) *dynamic.Scheme {
	neutral := dynamic.NewDynamicScheme(seed, dynamic.VariantTonalSpot, contrast, dark, dynamic.PlatformPhone, dynamic.Version2025)
	recipe, ok := dmsPalettes[variant]
	if !ok {
		return dynamic.NewDynamicScheme(seed, variant, contrast, dark, dynamic.PlatformPhone, dynamic.Version2025,
			nil, nil, nil, &neutral.NeutralPalette, &neutral.NeutralVariantPalette)
	}
	own := dynamic.NewDynamicScheme(seed, variant, contrast, dark, dynamic.PlatformPhone, dynamic.Version2025)
	secondaryHue, tertiaryHue := own.SecondaryPalette.Hue, own.TertiaryPalette.Hue
	if variant == dynamic.VariantExpressive {
		old := dynamic.NewDynamicScheme(seed, variant, contrast, dark, dynamic.PlatformPhone, dynamic.Version2021)
		secondaryHue, tertiaryHue = old.SecondaryPalette.Hue, old.TertiaryPalette.Hue
	}
	return dynamic.NewDynamicScheme(seed, recipe.rules, contrast, dark, dynamic.PlatformPhone, dynamic.Version2025,
		palettes.FromHueAndChroma(own.PrimaryPalette.Hue, recipe.primary),
		palettes.FromHueAndChroma(secondaryHue, recipe.secondary),
		palettes.FromHueAndChroma(tertiaryHue, recipe.tertiary),
		&neutral.NeutralPalette, &neutral.NeutralVariantPalette)
}

func newScheme(seed color.Hct, variant dynamic.Variant, contrast float64, dark bool, version string) *dynamic.Scheme {
	switch version {
	case "dms":
		return newDMSScheme(seed, variant, contrast, dark)
	case "2025":
		return dynamic.NewDynamicScheme(seed, variant, contrast, dark, dynamic.PlatformPhone, dynamic.Version2025)
	default:
		return dynamic.NewDynamicScheme(seed, variant, contrast, dark, dynamic.PlatformPhone, dynamic.Version2021)
	}
}

// Android framework names tones as 1000 - tone*10: system_accent1_0 is tone
// 100 (white), system_accent1_500 is tone 50, system_accent1_1000 is tone 0
// (black). The 10 and 50 suffixes are tones 99 and 95.
var androidTones = []struct {
	suffix string
	tone   float64
}{
	{"0", 100}, {"10", 99}, {"50", 95}, {"100", 90}, {"200", 80},
	{"300", 70}, {"400", 60}, {"500", 50}, {"600", 40}, {"700", 30},
	{"800", 20}, {"900", 10}, {"1000", 0},
}

func main() {
	seed := flag.String("seed", "", "source color (#rrggbb)")
	schemeType := flag.String("scheme", "scheme-tonal-spot", "matugen scheme name")
	spec := flag.String("spec", "dms", "matugen spec: 2021, 2025 or dms")
	contrast := flag.Float64("contrast", 0, "matugen contrast (-1..1)")
	flag.Parse()

	if *seed == "" {
		fmt.Fprintln(os.Stderr, "--seed is required")
		os.Exit(2)
	}
	seedHex := strings.TrimSpace(*seed)
	if !strings.HasPrefix(seedHex, "#") {
		seedHex = "#" + seedHex
	}
	variant, ok := schemeVariants[*schemeType]
	if !ok {
		fmt.Fprintf(os.Stderr, "unsupported scheme %q\n", *schemeType)
		os.Exit(3)
	}
	version := *spec
	if version != "2021" && version != "2025" && version != "dms" {
		version = "2021"
	}
	if version != "2021" && *contrast < 0 {
		*contrast = 0
	}
	// DMS falls back to matugen's own 2021 palette for schemes its 2025
	// generator does not implement.
	if version != "2021" && !specSupportsScheme(*schemeType) {
		version = "2021"
	}
	seedArgb, err := color.ARGBFromHex(seedHex)
	if err != nil {
		fmt.Fprintf(os.Stderr, "invalid seed %q: %v\n", *seed, err)
		os.Exit(2)
	}
	scheme := newScheme(seedArgb.ToHct(), variant, *contrast, true, version)
	for _, palette := range []struct {
		name string
		p    *palettes.TonalPalette
	}{
		{"accent1", &scheme.PrimaryPalette},
		{"accent2", &scheme.SecondaryPalette},
		{"accent3", &scheme.TertiaryPalette},
		{"neutral1", &scheme.NeutralPalette},
		{"neutral2", &scheme.NeutralVariantPalette},
	} {
		for _, t := range androidTones {
			hex := strings.TrimPrefix(strings.ToLower(palette.p.Tone(t.tone).HexRGB()), "#")
			fmt.Printf("  <item target=\"color/system_%s_%s\" value=\"0xff%s\" />\n",
				palette.name, t.suffix, hex)
		}
	}
	// Play Store's Material Next theme and similar client-side palette builders
	// read the framework palette key colors (not only the tonal roles).
	keyColors := []struct {
		name string
		p    *palettes.TonalPalette
	}{
		{"primary", &scheme.PrimaryPalette},
		{"secondary", &scheme.SecondaryPalette},
		{"tertiary", &scheme.TertiaryPalette},
		{"neutral", &scheme.NeutralPalette},
		{"neutral_variant", &scheme.NeutralVariantPalette},
	}
	for _, mode := range []string{"light", "dark"} {
		for _, kc := range keyColors {
			hex := strings.TrimPrefix(strings.ToLower(kc.p.KeyColor.ToARGB().HexRGB()), "#")
			fmt.Printf("  <item target=\"color/system_palette_key_color_%s_%s\" value=\"0xff%s\" />\n",
				kc.name, mode, hex)
		}
	}
}
