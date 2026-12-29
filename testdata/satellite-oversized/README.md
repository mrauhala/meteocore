# Satellite files over the block cap

Synthetic (#1614), without coordinates or values: engine-satellite must
refuse them from the field's stated shape alone.

- `wide_row.nc`: an unchunked field whose rows are 20 million pixels.
- `huge_chunk.nc`: a field stored as one chunk of 25 million pixels.

    ncgen -4 -x -o <name>.nc <name>.cdl
