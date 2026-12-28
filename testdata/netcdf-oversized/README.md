# NetCDF coordinate over the read cap

Synthetic (#1614). `oversized_axis.nc` states a `time` and an `x` coordinate
of 3 million `double` values, 24 MB each, and holds no value of either, so
the file is a few KB. engine-netcdf must refuse them from the metadata.

    ncgen -4 -x -o oversized_axis.nc oversized_axis.cdl
