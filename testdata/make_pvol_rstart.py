"""Regenerate pvol-rstart.h5 with h5py and numpy (test dependencies only).

One V2_3 volume: a sweep whose bins start at the radar and one whose
`rstart` is 1.5. engine-odim's tests patch the version in place.
"""
from pathlib import Path

import h5py
import numpy as np
with h5py.File(Path(__file__).with_name('pvol-rstart.h5'), 'w', libver='earliest') as f:
    f.attrs['Conventions']=np.bytes_('ODIM_H5/V2_3')
    g=f.create_group('what')
    for k,v in {'object':'PVOL','date':'20260916','time':'120000','source':'NOD:test'}.items(): g.attrs[k]=np.bytes_(v)
    g=f.create_group('where')
    for k,v in {'lon':24.5,'lat':60.3,'height':100.0}.items(): g.attrs[k]=v
    for n,rstart in ((1,0.0),(2,1.5)):
        d=f.create_group(f'dataset{n}'); w=d.create_group('where')
        for k,v in {'elangle':n*0.5,'nbins':8,'nrays':4,'rscale':500.0,'rstart':rstart,'a1gate':0}.items(): w.attrs[k]=v
        g=d.create_group('data1'); w=g.create_group('what')
        w.attrs['quantity']=np.bytes_('DBZH')
        for k,v in {'gain':0.5,'offset':-32.0,'nodata':255.0,'undetect':0.0}.items(): w.attrs[k]=v
        g.create_dataset('data',data=np.tile(np.arange(1,9,dtype='u1'),(4,1)))
