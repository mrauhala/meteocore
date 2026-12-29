"""Regenerate odim-f32-composite.h5 with h5py and numpy (test dependencies only).

A V2_3 composite of 5 rows by 7 columns whose pixels are stored as float32
physical values, gzipped in 3 x 4 chunks, so that its last chunks reach past
the grid. `nodata` is a float64 attribute that no float32 holds exactly, as
Python writers leave it; the pixels hold its nearest float32.
"""
from pathlib import Path

import h5py
import numpy as np

NODATA, UNDETECT = -9999.1, -32.5
ROWS, COLS = 5, 7

# -10.0, -9.7, ... in float32, west to east and north to south.
data = (np.arange(ROWS * COLS, dtype='f4') * np.float32(0.3) - np.float32(10)).reshape(ROWS, COLS)
data[0, 0] = NODATA
data[4, 6] = UNDETECT


def attrs(parent, name, values):
    g = parent.create_group(name)
    for k, v in values.items():
        g.attrs[k] = np.bytes_(v) if isinstance(v, str) else v


with h5py.File(Path(__file__).with_name('odim-f32-composite.h5'), 'w', libver='earliest') as f:
    f.attrs['Conventions'] = np.bytes_('ODIM_H5/V2_3')
    attrs(f, 'what', {'object': 'COMP', 'version': 'H5rad 2.3', 'date': '20260916', 'time': '120000', 'source': 'ORG:0'})
    west, south, east, north = 20.0, 60.0, 23.5, 62.5
    attrs(f, 'where', {
        'projdef': '+proj=longlat +datum=WGS84 +no_defs', 'xsize': COLS, 'ysize': ROWS, 'xscale': 0.5, 'yscale': 0.5,
        'LL_lon': west, 'LL_lat': south, 'UL_lon': west, 'UL_lat': north,
        'UR_lon': east, 'UR_lat': north, 'LR_lon': east, 'LR_lat': south,
    })
    d = f.create_group('dataset1')
    attrs(d, 'what', {'product': 'COMP', 'startdate': '20260916', 'starttime': '120000', 'enddate': '20260916', 'endtime': '120000'})
    g = d.create_group('data1')
    attrs(g, 'what', {'quantity': 'DBZH', 'gain': 1.0, 'offset': 0.0, 'nodata': NODATA, 'undetect': UNDETECT})
    g.create_dataset('data', data=data, chunks=(3, 4), compression='gzip')
