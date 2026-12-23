# droidloom-monet-palette

Generates the Android framework tonal palette (and palette key colour) items
that the Droidloom Monet overlay appends to the semantic role XML.

It mirrors DMS's in-process palette generator (`core/internal/matugen/spec.go`
and `dux-go/material/dynamic`) so the values match `dms-colors.json` for the
configured seed, scheme, spec and contrast.

## Build

```sh
cd contrib/y900/monet/palette-gen
go build -o ../overlay/droidloom-monet-palette .
```

The module pins the same `github.com/duxlabs-dev/dux-go` pseudo-version that
the DMS checkout uses (`v1.6.3-0.20261216154352-fb41940152d7`). Build on the
Y900 board (Go 1.27) or any Go 1.25+ host with that module cached; `go.sum` is
included. `install-root-overlay.sh` installs the built binary as
`/usr/local/libexec/droidloom-monet-palette`.

## Test

```sh
./droidloom-monet-palette --seed '#d89133' --scheme scheme-tonal-spot \
  --spec dms --contrast 0 | head
```
