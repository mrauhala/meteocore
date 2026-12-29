"""Regenerate pvol-how-quality.h5 with h5py and numpy (test dependencies only).

A V2_3 volume whose `how` groups and quality groups follow what OPERA
members' files hold: beam widths and the Nyquist velocity at the root, at
the sweep, or both, and quality groups under a sweep and under a moment,
some without a `how/task` or a `what/quantity`.
"""
from pathlib import Path

import h5py
import numpy as np


def attrs(group, name, values):
    g = group.create_group(name)
    for k, v in values.items():
        g.attrs[k] = np.bytes_(v) if isinstance(v, str) else v


def quality(parent, n, task=None, quantity=None):
    g = parent.create_group(f'quality{n}')
    what = {'gain': 0.004, 'offset': 0.0}
    if quantity:
        what['quantity'] = quantity
    attrs(g, 'what', what)
    if task:
        attrs(g, 'how', {'task': task})
    g.create_dataset('data', data=np.full((4, 8), 200, dtype='u1'))


with h5py.File(Path(__file__).with_name('pvol-how-quality.h5'), 'w', libver='earliest') as f:
    f.attrs['Conventions'] = np.bytes_('ODIM_H5/V2_3')
    attrs(f, 'what', {'object': 'PVOL', 'date': '20260916', 'time': '120000', 'source': 'NOD:test'})
    attrs(f, 'where', {'lon': 24.5, 'lat': 60.3, 'height': 100.0})
    attrs(f, 'how', {'beamwidth': 1.1, 'beamwV': 0.9, 'NI': 24.0})
    # Sweep 1 states nothing itself; sweep 2 its own width and velocity;
    # sweep 3 the 0 some writers put for "unknown".
    for n, how in ((1, {}), (2, {'beamwidth': 0.8, 'NI': 40.125}), (3, {'beamwH': 0.0, 'NI': 0.0})):
        d = f.create_group(f'dataset{n}')
        attrs(d, 'where', {'elangle': n * 0.5, 'nbins': 8, 'nrays': 4, 'rscale': 1000.0, 'rstart': 0.0, 'a1gate': 0})
        attrs(d, 'how', how)
        g = d.create_group('data1')
        attrs(g, 'what', {'quantity': 'DBZH', 'gain': 0.5, 'offset': -32.0, 'nodata': 255.0, 'undetect': 0.0})
        g.create_dataset('data', data=np.full((4, 8), n, dtype='u1'))
        if n == 1:
            quality(d, 1, task='pl.imgw.quality.qi_total')
            quality(d, 2, task='se.smhi.detector.beamblockage')
            quality(g, 1, task='fi.fmi.rack.AnDRe.Detector.OverallQuality', quantity='QIND')
            quality(g, 2, quantity='CLASS')
