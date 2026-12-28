#!/usr/bin/env python3
"""Write the CDL of the `_Unsigned` fixture.

Usage: make_cdl.py > unsigned.cdl
Then:  ncgen -k nc4 -o unsigned_nc4.nc unsigned.cdl
       ncgen -k classic -o unsigned_classic.nc unsigned.cdl

One step of a 4 x 3 latitude/longitude grid. Every field but the last two
spans the unsigned range of a signed type marked `_Unsigned = "true"`,
row by row, with the last cell filled. CDL writes the signed number of the
same bits: raw 40000 in a short is -25536.
"""

LAT = [62.0, 61.0, 60.0]
# Packed in a short with scale 0.01: raw 33000 to 34500, past 32767.
LON = [330.0, 335.0, 340.0, 345.0]


def signed(raw, bits):
    return raw - (1 << bits) if raw >= 1 << (bits - 1) else raw


def packed(raws, bits, suffix):
    return ", ".join(f"{signed(raw, bits)}{suffix}" for raw in raws)


def variable(cdl_type, name, attributes):
    lines = [f"\t{cdl_type} {name}(time, lat, lon) ;", f'\t\t{name}:units = "1" ;']
    lines += [f"\t\t{name}:{attribute} ;" for attribute in attributes]
    return "\n".join(lines)


SHORTS = [0, 1, 100, 32767, 32768, 40000, 50000, 60000, 65000, 65533, 65534, 65535]
BYTES = [0, 1, 100, 127, 128, 150, 180, 200, 220, 253, 254, 255]
INTS = [0, 1, 100, 2**31 - 1, 2**31, 3 * 10**9, 3500000000, 4 * 10**9, 4100000000, 2**32 - 3, 2**32 - 2, 2**32 - 1]


def main():
    fields = [
        variable("short", "u_short", ['_Unsigned = "true"', "scale_factor = 0.01", "_FillValue = -1s"]),
        variable("byte", "u_byte", ['_Unsigned = "true"', "scale_factor = 0.5", "add_offset = -10.", "_FillValue = -1b"]),
        variable("int", "u_int", ['_Unsigned = "true"', "scale_factor = 1.e-07", "missing_value = -1"]),
        variable("short", "s_short", ["scale_factor = 0.01", "_FillValue = -1s"]),
        variable("short", "f_short", ['_Unsigned = "false"', "scale_factor = 0.01", "_FillValue = -1s"]),
    ]
    data = [
        ("u_short", packed(SHORTS, 16, "s")),
        ("u_byte", packed(BYTES, 8, "b")),
        ("u_int", packed(INTS, 32, "")),
        ("s_short", packed(SHORTS, 16, "s")),
        ("f_short", packed(SHORTS, 16, "s")),
    ]
    print(
        f"""netcdf unsigned {{
dimensions:
	time = 1 ;
	lat = {len(LAT)} ;
	lon = {len(LON)} ;
variables:
	double time(time) ;
		time:standard_name = "time" ;
		time:units = "hours since 2026-01-01 00:00:00" ;
	float lat(lat) ;
		lat:standard_name = "latitude" ;
		lat:units = "degrees_north" ;
	short lon(lon) ;
		lon:standard_name = "longitude" ;
		lon:units = "degrees_east" ;
		lon:_Unsigned = "true" ;
		lon:scale_factor = 0.01 ;
{chr(10).join(fields)}

// global attributes:
		:Conventions = "CF-1.8" ;
		:title = "Synthetic unsigned integers in signed types, MeteoCore test fixture" ;
data:

 time = 0 ;

 lat = {", ".join(str(v) for v in LAT)} ;

 lon = {packed([round(v / 0.01) for v in LON], 16, "s")} ;
{"".join(f"{chr(10)} {name} = {values} ;{chr(10)}" for name, values in data)}}}"""
    )


if __name__ == "__main__":
    main()
