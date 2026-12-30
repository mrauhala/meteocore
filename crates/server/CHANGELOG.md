# Changelog

## [0.17.0](https://github.com/mrauhala/meteocore/compare/v0.16.0...v0.17.0) (2026-12-30)


### ⚠ Breaking Changes

* **api-edr:** answer 400 to unknown query parameters on every EDR and 3D Tiles route ([#1727](https://github.com/mrauhala/meteocore/issues/1727)) ([e432d33](https://github.com/mrauhala/meteocore/commit/e432d332be15e2877a52dbf3557f052ff098f7d2))
* **api-features:** reject spaces in sortby and declare Part 8 Sorting ([#1729](https://github.com/mrauhala/meteocore/issues/1729)) ([bb5a178](https://github.com/mrauhala/meteocore/commit/bb5a1780872062b7b749cfc0b614a313a5138dd1))
* **postgis:** label pools on /metrics with a hash, not user@host:port/db ([#1757](https://github.com/mrauhala/meteocore/issues/1757)) ([0e703f7](https://github.com/mrauhala/meteocore/commit/0e703f79511a2d828393bc912839b6f61db5f643))
* **edr:** answer 404 only when a query lies wholly outside the collection's area ([#1761](https://github.com/mrauhala/meteocore/issues/1761)) ([54f6a9a](https://github.com/mrauhala/meteocore/commit/54f6a9a37f7a0671cb867986629112071326e0fd))


### Features

* **workbench:** top bar in place of the sidebar, neutral colours, landing page by WIS2 topic ([#1620](https://github.com/mrauhala/meteocore/issues/1620)) ([358f38f](https://github.com/mrauhala/meteocore/commit/358f38f4c4f811e8b6a8075059c2619fb80772d4))
* **workbench:** one-line request bar, new footer, centred landing page ([#1622](https://github.com/mrauhala/meteocore/issues/1622)) ([689e949](https://github.com/mrauhala/meteocore/commit/689e9494cc1d61b75584effc3979dadb0e374454))
* **storage:** read Azure Blob containers with a renewed SAS token ([#1642](https://github.com/mrauhala/meteocore/issues/1642)) ([cf67edb](https://github.com/mrauhala/meteocore/commit/cf67edbc3f290d83a4dab7e9ab67601bb9a2de62))
* **engine-grib:** fall back to a second source while the first throttles or is down ([#1646](https://github.com/mrauhala/meteocore/issues/1646)) ([09eac31](https://github.com/mrauhala/meteocore/commit/09eac316fb47977cb48b91309e67ebd073459cf4))
* **engine-netcdf:** keep the discovered files across a restart ([#1673](https://github.com/mrauhala/meteocore/issues/1673)) ([df7de74](https://github.com/mrauhala/meteocore/commit/df7de747816d88b33bf59e753fa43115f5f25bd9))
* **api-mcp:** let get_cell_track return only the named properties ([#1689](https://github.com/mrauhala/meteocore/issues/1689)) ([caf27f7](https://github.com/mrauhala/meteocore/commit/caf27f7f63446625c133432384131af738ac98dc))
* **metrics:** time colourising and encoding apart, by output size and format ([#1694](https://github.com/mrauhala/meteocore/issues/1694)) ([a845481](https://github.com/mrauhala/meteocore/commit/a84548136900d9008f09195637606d5275881055))
* **engine-geotiff:** answer null in EDR for a configured no-echo value ([#1691](https://github.com/mrauhala/meteocore/issues/1691)) ([1081139](https://github.com/mrauhala/meteocore/commit/10811391571b257784c7686283bec377478b1ad2))
* **engine-grib:** finish a run once every expected step is read ([#1712](https://github.com/mrauhala/meteocore/issues/1712)) ([1e2dc38](https://github.com/mrauhala/meteocore/commit/1e2dc3890c695b4f78eb78cc4bba9ddd3067a183))
* **engine-postgis:** connect to the database over TLS ([#1702](https://github.com/mrauhala/meteocore/issues/1702)) ([b861dc0](https://github.com/mrauhala/meteocore/commit/b861dc00aeedd2f1fe694d3cc2344327a7f5cd06))
* **api-features:** publish each collection's sortable properties ([#1715](https://github.com/mrauhala/meteocore/issues/1715)) ([eec0b4e](https://github.com/mrauhala/meteocore/commit/eec0b4e09bd0ca77be2a6facadfaf7c146a69fc5))
* **api-edr:** plot a time series of vertical profiles as a time-height section ([#1717](https://github.com/mrauhala/meteocore/issues/1717)) ([029bf9b](https://github.com/mrauhala/meteocore/commit/029bf9b1d951d36051e2763f354fb26edf5d4c0d))
* **engine-odim:** read beam widths, Nyquist velocity and quality groups ([#1718](https://github.com/mrauhala/meteocore/issues/1718)) ([37ef97b](https://github.com/mrauhala/meteocore/commit/37ef97bf2fba9f1baff6e9002839fed6af20a86c))
* **engine-odim:** forget radar sites absent for a configured time ([#1720](https://github.com/mrauhala/meteocore/issues/1720)) ([f1ee259](https://github.com/mrauhala/meteocore/commit/f1ee25920c4679d769741458b34e5cc0d328d541))
* **api-common:** send a Content-Security-Policy with every HTML page ([#1719](https://github.com/mrauhala/meteocore/issues/1719)) ([54d1b10](https://github.com/mrauhala/meteocore/commit/54d1b108f8729035644f4d1611a6fa8ca883bc97))
* **api-edr:** make f=png charts of four or more parameters readable ([#1728](https://github.com/mrauhala/meteocore/issues/1728)) ([fb02dbc](https://github.com/mrauhala/meteocore/commit/fb02dbcb6783a8ef2f8d01c3147556a9b2bce651))
* **api-3dtiles:** legend for echo tops and isosurface shells ([#1736](https://github.com/mrauhala/meteocore/issues/1736)) ([95d3d2e](https://github.com/mrauhala/meteocore/commit/95d3d2ecfffdf7ba3360e476986fd4b1d25be121))
* **preview:** say why the map is empty, and draw a faint graticule ([#1738](https://github.com/mrauhala/meteocore/issues/1738)) ([6f89fdf](https://github.com/mrauhala/meteocore/commit/6f89fdf7e989ee8497748797e7545f38cfd06a73))
* **engine-odim:** give dimensionless radar moments the unit 1 ([#1743](https://github.com/mrauhala/meteocore/issues/1743)) ([fdb64da](https://github.com/mrauhala/meteocore/commit/fdb64daa432b8e83f70b44f881fdaf963a8c24be))
* link JSON landing pages to their HTML form ([#1750](https://github.com/mrauhala/meteocore/issues/1750)) ([9934b2c](https://github.com/mrauhala/meteocore/commit/9934b2c04aab3ae8d78744ea84c54cf1802dd7d6))
* credit a collection's data provider with [collections.attribution] ([#1749](https://github.com/mrauhala/meteocore/issues/1749)) ([05dcf29](https://github.com/mrauhala/meteocore/commit/05dcf29e6dcfdb76050e8403a4ecce5f129e190b))
* **nowcast:** serve the impact ETA as impact_boundary_eta_minutes ([#1752](https://github.com/mrauhala/meteocore/issues/1752)) ([c66efc4](https://github.com/mrauhala/meteocore/commit/c66efc4347745848a17897c57f660dbcb23d6b23))
* **querydata:** read gzip-compressed .sqd.gz files ([#1756](https://github.com/mrauhala/meteocore/issues/1756)) ([c0db3be](https://github.com/mrauhala/meteocore/commit/c0db3be6a05e4e7942d4ed7935d0205fdbda7da2))
* **server:** offer parameter-scoped styles in the preview ([#1742](https://github.com/mrauhala/meteocore/issues/1742)) ([dd9778f](https://github.com/mrauhala/meteocore/commit/dd9778f8e2baa722712f90ac7ba14d2f0ebe3975))
* **querydata:** serve a chosen vertical level ([#1755](https://github.com/mrauhala/meteocore/issues/1755)) ([820f2ab](https://github.com/mrauhala/meteocore/commit/820f2ab0b7476b923c43330c9f5d6ac44c2dfabf))
* **server:** serve /metrics on an address of its own with [server] ops_listen ([#1758](https://github.com/mrauhala/meteocore/issues/1758)) ([e9e9ae3](https://github.com/mrauhala/meteocore/commit/e9e9ae3859b9ade0506378d5ec506ecd829c351b))
* **querydata:** read bzip2-compressed .sqd.bz2 files ([#1759](https://github.com/mrauhala/meteocore/issues/1759)) ([0e99f65](https://github.com/mrauhala/meteocore/commit/0e99f65d6b46095ebff990092694008aa3ea4593))
* **server:** log the client's network with [server] log_client_network ([#1760](https://github.com/mrauhala/meteocore/issues/1760)) ([cc559d1](https://github.com/mrauhala/meteocore/commit/cc559d17b1abe269f942aec92e34945d1c900001))
* **storage:** probe sources with a file per parameter by name template ([#1763](https://github.com/mrauhala/meteocore/issues/1763)) ([da1a0bf](https://github.com/mrauhala/meteocore/commit/da1a0bfa428f8aeaae0f1422ae3f0ce1da42b13e))
* **grib:** decode JPEG 2000 packed fields ([#1764](https://github.com/mrauhala/meteocore/issues/1764)) ([e417841](https://github.com/mrauhala/meteocore/commit/e417841bcb3941cc23453fda2432499f0d124e05))
* **grib:** serve files found by name, one message each ([#1766](https://github.com/mrauhala/meteocore/issues/1766)) ([61fcd9a](https://github.com/mrauhala/meteocore/commit/61fcd9ad54dd8af1a1365921870bcae122493855))
* **core:** resample unstructured grids onto a regular lattice ([#1767](https://github.com/mrauhala/meteocore/issues/1767)) ([871eea8](https://github.com/mrauhala/meteocore/commit/871eea82d89ceafac9057c13c82c1d8bb3c4789e))
* **grib:** serve ICON-EU from DWD's open data server ([#1768](https://github.com/mrauhala/meteocore/issues/1768)) ([7ee8391](https://github.com/mrauhala/meteocore/commit/7ee83918e5cf2f3926d2f18669ae21550d310bf2))
* **storage:** take files a push feed announces in the template prober ([#1772](https://github.com/mrauhala/meteocore/issues/1772)) ([d858b7e](https://github.com/mrauhala/meteocore/commit/d858b7efc31898594df49f068cfd786d415d7cab))
* **grib:** find files by the server's directory listings ([#1775](https://github.com/mrauhala/meteocore/issues/1775)) ([a0fe0f1](https://github.com/mrauhala/meteocore/commit/a0fe0f1cd87d6e5e4ee29551dd482cb5b7ec91e6))


### Bug Fixes

* **core:** place the inverse of a southern Lambert cone on its own side of the globe ([#1629](https://github.com/mrauhala/meteocore/issues/1629)) ([15a07f7](https://github.com/mrauhala/meteocore/commit/15a07f7703fbb7438194dce5b5697c47cf98e01e))
* **engine-netcdf:** read _Unsigned = "true" integers as unsigned ([#1636](https://github.com/mrauhala/meteocore/issues/1636)) ([fa79188](https://github.com/mrauhala/meteocore/commit/fa79188de7fb82cd776ef11cf1b681713b2d8385))
* **datetime:** accept a half-bounded interval with an empty side ([#1640](https://github.com/mrauhala/meteocore/issues/1640)) ([23e644d](https://github.com/mrauhala/meteocore/commit/23e644d3aa793407bae7460542b7b8b0a4ab1a74))
* **engine-postgis,station-grid:** release query workers while waiting, bound connects, stream strikes, parse the stations filter ([#1628](https://github.com/mrauhala/meteocore/issues/1628)) ([52e7a7d](https://github.com/mrauhala/meteocore/commit/52e7a7d0c58c41492af8953dd68311206d82b898))
* **geotiff:** reject a GeoKey that points past the double parameters ([#1630](https://github.com/mrauhala/meteocore/issues/1630)) ([7623053](https://github.com/mrauhala/meteocore/commit/7623053d1cc2244ac992317a673e140906ab24ae))
* **engine-odim:** read rstart in kilometres before ODIM_H5 V2.4 ([#1634](https://github.com/mrauhala/meteocore/issues/1634)) ([d0507b3](https://github.com/mrauhala/meteocore/commit/d0507b3edd35137185c65fd7a5312344b59a0ac1))
* **api-edr:** keep stations at one place apart in a datetime list ([#1639](https://github.com/mrauhala/meteocore/issues/1639)) ([1192fcd](https://github.com/mrauhala/meteocore/commit/1192fcd2fc6d4f220af58d7670cbe4d475c04fd4))
* **storage:** read the bucket and endpoint from every S3 URL form ([#1650](https://github.com/mrauhala/meteocore/issues/1650)) ([7ce3b4f](https://github.com/mrauhala/meteocore/commit/7ce3b4fd6dc9130b12dcec9d4cd200598a084cf0))
* **geotiff:** match a shortened Float32 nodata value ([#1631](https://github.com/mrauhala/meteocore/issues/1631)) ([0f1199f](https://github.com/mrauhala/meteocore/commit/0f1199f9c950c497cf1cc07d2ebe1940ffe70a2a))
* **engine-odim:** register bilinear polar maps on cell centres ([#1635](https://github.com/mrauhala/meteocore/issues/1635)) ([e7b1988](https://github.com/mrauhala/meteocore/commit/e7b1988aa1f70aa2f66cc0ccb3a2d7b3ec05bbf4))
* **geotiff:** end STAC window listings at the request deadline and stop repeating them ([#1637](https://github.com/mrauhala/meteocore/issues/1637)) ([d5c9986](https://github.com/mrauhala/meteocore/commit/d5c998667306d1a4a5ee6ece5a7623adf797b71e))
* **engine-grib:** answer EDR queries east of 180° on a grid across the antimeridian ([#1649](https://github.com/mrauhala/meteocore/issues/1649)) ([aad5c93](https://github.com/mrauhala/meteocore/commit/aad5c93239fed8e615e773c6dd38e3f88849673f))
* **engine-grib:** read wgrib2 accumulation windows printed in days ([#1652](https://github.com/mrauhala/meteocore/issues/1652)) ([1199416](https://github.com/mrauhala/meteocore/commit/1199416b0870245445ca58e2adfe64ff74aa205d))
* **server:** restart a poll loop that panicked, and show it in /health ([#1651](https://github.com/mrauhala/meteocore/issues/1651)) ([6ca0045](https://github.com/mrauhala/meteocore/commit/6ca004556908550c9c6601be253095e515f28ad0))
* **engine-grib:** place an ECMWF index at its own step, never at step 0 ([#1653](https://github.com/mrauhala/meteocore/issues/1653)) ([5b64b70](https://github.com/mrauhala/meteocore/commit/5b64b7027436659e9ed52cc2d1537eeab79ee1fc))
* **geotiff:** do not take an internal mask for an overview ([#1632](https://github.com/mrauhala/meteocore/issues/1632)) ([432aad6](https://github.com/mrauhala/meteocore/commit/432aad6186ba33c088322de77cba11a48ebbe7b8))
* **server:** limit failed admin attempts, trust one forwarding header family, redact secrets ([#1641](https://github.com/mrauhala/meteocore/issues/1641)) ([612f212](https://github.com/mrauhala/meteocore/commit/612f2127cb5efc619300cbeb12baa265f3a1e1bd))
* **geotiff:** read the tiepoint of a point-registered file as a pixel centre ([#1633](https://github.com/mrauhala/meteocore/issues/1633)) ([717f61a](https://github.com/mrauhala/meteocore/commit/717f61a56716b9977eb29e83aa88cd52d069b12f))
* **engine-grib:** skip index steps longer than any forecast instead of panicking ([#1661](https://github.com/mrauhala/meteocore/issues/1661)) ([32cd289](https://github.com/mrauhala/meteocore/commit/32cd28945ab649741cf375e2cb6e29eeb9e1e3e2))
* **engine-grib:** read passed-over index files once and advertise no empty step ([#1663](https://github.com/mrauhala/meteocore/issues/1663)) ([c4958c2](https://github.com/mrauhala/meteocore/commit/c4958c2881cded2f3e84fccdd65578fc8f4d9e80))
* **sources:** cap GRIB index files and message lengths, bound CAP query links, tighten STAC and http checks ([#1664](https://github.com/mrauhala/meteocore/issues/1664)) ([6cb80d5](https://github.com/mrauhala/meteocore/commit/6cb80d54800655989bbfc2e669d7c007a41f1173))
* **engine-grib:** catalogue the 0 h step of ECMWF IFS runs again ([#1667](https://github.com/mrauhala/meteocore/issues/1667)) ([2eb66a5](https://github.com/mrauhala/meteocore/commit/2eb66a52bc3d3cff064ca6f58e0ad88109f0e30d))
* **engine-grib:** draw a regional grid across the antimeridian in projected maps ([#1672](https://github.com/mrauhala/meteocore/issues/1672)) ([0e7bf7a](https://github.com/mrauhala/meteocore/commit/0e7bf7a69d319ac089480ceb907e6ee5c3345059))
* **ds-storage:** let background requests through a host cut to one request ([#1676](https://github.com/mrauhala/meteocore/issues/1676)) ([c938525](https://github.com/mrauhala/meteocore/commit/c93852503f445a5a98dfca85bdd39523456910bd))
* **engine-grib:** place sub-hourly steps at their own time and read a refused index once ([#1674](https://github.com/mrauhala/meteocore/issues/1674)) ([6f5745d](https://github.com/mrauhala/meteocore/commit/6f5745d3bc5516eb1a13397197bbe92be8cf3b25))
* **config:** keep URL secrets out of Debug output, parse errors and download logs ([#1675](https://github.com/mrauhala/meteocore/issues/1675)) ([3144a34](https://github.com/mrauhala/meteocore/commit/3144a3462f6b873f6110b6c9ead06e8e897fd465))
* **engine-grib:** leave out ECMWF's 0 h window placeholders and name isothermal levels ([#1680](https://github.com/mrauhala/meteocore/issues/1680)) ([6d676b8](https://github.com/mrauhala/meteocore/commit/6d676b8b978c696c0e3755f4e656d38f333d995e))
* **ds-storage:** bound remote listings and add an opt-in for plain-http sources ([#1681](https://github.com/mrauhala/meteocore/issues/1681)) ([fbb52d4](https://github.com/mrauhala/meteocore/commit/fbb52d4d8aefb86d1f37735cfc24733bbb6f1ec4))
* **engine-postgis:** pick the same station when several are equally near ([#1682](https://github.com/mrauhala/meteocore/issues/1682)) ([8402375](https://github.com/mrauhala/meteocore/commit/84023752ce1c7c5a7a255f80c6517b9d2caece56))
* **engine-netcdf:** keep the finished runs while a local directory's new run arrives ([#1684](https://github.com/mrauhala/meteocore/issues/1684)) ([94fa06a](https://github.com/mrauhala/meteocore/commit/94fa06a271b9c36f9474baae973e39a022fb1e6e))
* **engine-grib:** read no run below the kept ones after a quiet restart ([#1685](https://github.com/mrauhala/meteocore/issues/1685)) ([68996c1](https://github.com/mrauhala/meteocore/commit/68996c126631cc004e68d89848d5b896c32c902a))
* **ds-wis2:** connect to the address that was checked and complete the download policy ([#1686](https://github.com/mrauhala/meteocore/issues/1686)) ([3347bad](https://github.com/mrauhala/meteocore/commit/3347bad54131e45ba8269a6a9aa4d2573e16564d))
* **edr:** report longitudes the same way for every grid across the antimeridian ([#1688](https://github.com/mrauhala/meteocore/issues/1688)) ([3db7301](https://github.com/mrauhala/meteocore/commit/3db7301eeaeb71bef0eb1b3509bfbbefdca0e82f))
* **engine-zarr:** reserve decoder state for every read and keep fan-out off the last half of the budget ([#1693](https://github.com/mrauhala/meteocore/issues/1693)) ([eed6f9f](https://github.com/mrauhala/meteocore/commit/eed6f9fa5442b70c0d9e20e93685e3cad588af9a))
* **ds-render:** draw a single-parameter collection in one palette, named or not ([#1687](https://github.com/mrauhala/meteocore/issues/1687)) ([bbded3f](https://github.com/mrauhala/meteocore/commit/bbded3f121cf3e9a0caf5de2b5b6782376ada19b))
* **nowcast:** weigh the positive-CG share by the flashes it is over ([#1698](https://github.com/mrauhala/meteocore/issues/1698)) ([67400d4](https://github.com/mrauhala/meteocore/commit/67400d471be20d98f4150207786bca3dce105fec))
* **api-wms:** accept WMS 1.3.0 Annex D reduced-precision times ([#1699](https://github.com/mrauhala/meteocore/issues/1699)) ([7348261](https://github.com/mrauhala/meteocore/commit/73482613d8df535b011e4a61892f282f9dc645c6))
* **api-wms:** serve an unlisted name of a one-quantity layer as that layer ([#1701](https://github.com/mrauhala/meteocore/issues/1701)) ([4c9561a](https://github.com/mrauhala/meteocore/commit/4c9561a754e2e335e4aee4e810c387cd71355317))
* **engine-zarr:** bound Blosc blocks, byte ranges and Icechunk's persisted limits ([#1703](https://github.com/mrauhala/meteocore/issues/1703)) ([6c883cc](https://github.com/mrauhala/meteocore/commit/6c883cc103757d08edcd97517c4d3d34a1bcf332))
* **nowcast:** fail a degenerate generation instead of stopping the poll loop ([#1704](https://github.com/mrauhala/meteocore/issues/1704)) ([0dbd531](https://github.com/mrauhala/meteocore/commit/0dbd5315b9300b2d7d72df2452b05d2b03c1452b))
* **api:** percent-encode a collection id in every link ([#1707](https://github.com/mrauhala/meteocore/issues/1707)) ([d70bb2c](https://github.com/mrauhala/meteocore/commit/d70bb2c01fab904f810394659e6053f607b752b4))
* **api-wms:** advertise per layer the runs that have it and the run drawn by default ([#1710](https://github.com/mrauhala/meteocore/issues/1710)) ([d66da76](https://github.com/mrauhala/meteocore/commit/d66da7660d77cb17a3e674d8dcb32848e1654796))
* **engine-odim:** cap the radar sites a polar-volume source registers ([#1705](https://github.com/mrauhala/meteocore/issues/1705)) ([83d8f6f](https://github.com/mrauhala/meteocore/commit/83d8f6fa610dfa085a5c03c10627b925fe0374a5))
* **engine-postgis:** list no station known only by future-dated rows ([#1697](https://github.com/mrauhala/meteocore/issues/1697)) ([11823e5](https://github.com/mrauhala/meteocore/commit/11823e56391a34187f7cb9ddc8271811d1d43dfa))
* **api-tiles:** fill a missed vector tile once, off the request worker ([#1711](https://github.com/mrauhala/meteocore/issues/1711)) ([367339a](https://github.com/mrauhala/meteocore/commit/367339a264b87ffe65429b1b7125e4ad74656eee))
* **engines:** budget GeoTIFF windows and satellite reads, cap stated sizes ([#1706](https://github.com/mrauhala/meteocore/issues/1706)) ([ae079ec](https://github.com/mrauhala/meteocore/commit/ae079ec21d02dd47caf5209080e40563a8f26c5b))
* **api-3dtiles:** say when the viewer cannot read the collection list ([#1700](https://github.com/mrauhala/meteocore/issues/1700)) ([bc0c9d9](https://github.com/mrauhala/meteocore/commit/bc0c9d90dc7e7e60301589ce47aa4f8d19d6cfc1))
* **api-tiles:** give the vector tilesets of a mixed collection their own resource ([#1716](https://github.com/mrauhala/meteocore/issues/1716)) ([a6ef648](https://github.com/mrauhala/meteocore/commit/a6ef648cba3b8436016da99b810e073eb0cce161))
* **engine-querydata:** serve grids across the antimeridian, and share one CRS84 envelope ([#1708](https://github.com/mrauhala/meteocore/issues/1708)) ([ca81426](https://github.com/mrauhala/meteocore/commit/ca81426ac64610f1a7c6c0e98bb48d0afb5556b7))
* **engine-geotiff:** refuse a band the files do not have, copy tiles by row ([#1721](https://github.com/mrauhala/meteocore/issues/1721)) ([b25ae2b](https://github.com/mrauhala/meteocore/commit/b25ae2be02a5a2bd468a6ca97ec4dbe3eac63f15))
* **derive:** draw a derived layer at a level all its inputs have ([#1722](https://github.com/mrauhala/meteocore/issues/1722)) ([636a24b](https://github.com/mrauhala/meteocore/commit/636a24ba9ff35cd15adb38f235402ff16f18c19e))
* **api-edr:** draw f=png charts of ten or more parameters ([#1724](https://github.com/mrauhala/meteocore/issues/1724)) ([332d71d](https://github.com/mrauhala/meteocore/commit/332d71d2bb4d422d93cb79c575613566863af65e))
* bound items bodies, legend renders, /metrics and 3D waiters on the request path ([#1709](https://github.com/mrauhala/meteocore/issues/1709)) ([4ee08f7](https://github.com/mrauhala/meteocore/commit/4ee08f79f5ac292716979275459d5ddc4ebdace7))
* **engine-geotiff:** read the configured band of files with separate band planes ([#1723](https://github.com/mrauhala/meteocore/issues/1723)) ([4e45848](https://github.com/mrauhala/meteocore/commit/4e45848d487d96aac299b79fbfad809e886a2b6f))
* **api-3dtiles:** replace the CARTO basemap with Esri's dark gray canvas ([#1725](https://github.com/mrauhala/meteocore/issues/1725)) ([cee5628](https://github.com/mrauhala/meteocore/commit/cee56285485e098e129fde27615e817a14b9da7e))
* **api-features:** accept a sortby property listed twice, document Part 8 support ([#1726](https://github.com/mrauhala/meteocore/issues/1726)) ([1574c48](https://github.com/mrauhala/meteocore/commit/1574c489c195fd31db6629ef1a65ca165666e7d8))
* **api-3dtiles:** harden the voxel encoder and viewer against malformed input ([#1730](https://github.com/mrauhala/meteocore/issues/1730)) ([d48901e](https://github.com/mrauhala/meteocore/commit/d48901eea4c261d0ea303070ab4dc5fdf28679ee))
* **api-3dtiles:** say when the 3D viewer is paused in a hidden window ([#1735](https://github.com/mrauhala/meteocore/issues/1735)) ([336576d](https://github.com/mrauhala/meteocore/commit/336576d3b539f6fca9e114791460aef9d9f730c9))
* log why a download failed, not only that it did ([#1732](https://github.com/mrauhala/meteocore/issues/1732)) ([3d78e60](https://github.com/mrauhala/meteocore/commit/3d78e60c6f012969a9c5209e777058057226ff4b))
* **engine-nowcast:** judge deviant movers only where the flow was matched ([#1733](https://github.com/mrauhala/meteocore/issues/1733)) ([1ef0017](https://github.com/mrauhala/meteocore/commit/1ef00170abf146daaa807f4a53eeab53bca80f01))
* **server:** keep load errors out of the public /health, cap the logged query ([#1748](https://github.com/mrauhala/meteocore/issues/1748)) ([3cf40cd](https://github.com/mrauhala/meteocore/commit/3cf40cd59c047b14529318c3b4387829bc76ac6f))
* **engine-odim:** warn once per volume file of undecodable pixel types ([#1737](https://github.com/mrauhala/meteocore/issues/1737)) ([2f488e0](https://github.com/mrauhala/meteocore/commit/2f488e0559edca73ac9e5e9118b49d4ef70787b5))
* **engine-odim:** read a polar volume rewritten in place again ([#1740](https://github.com/mrauhala/meteocore/issues/1740)) ([b20dbfc](https://github.com/mrauhala/meteocore/commit/b20dbfc6da0749c2f259b76056ca81439f15d7cc))
* **engine-station-grid:** advertise CRS84 as the storage CRS ([#1751](https://github.com/mrauhala/meteocore/issues/1751)) ([2823157](https://github.com/mrauhala/meteocore/commit/2823157fc552433df0509488935f93416ab34ce2))
* **server:** keep a style tagged with another parameter off single-parameter layers ([#1739](https://github.com/mrauhala/meteocore/issues/1739)) ([89e2d40](https://github.com/mrauhala/meteocore/commit/89e2d40db2b95293fae5c840fa0e4f03ab00a84b))
* **ds-3dtiles:** write mesh colours as linear light ([#1754](https://github.com/mrauhala/meteocore/issues/1754)) ([ac5b352](https://github.com/mrauhala/meteocore/commit/ac5b352f470a86c8559946e1ce429d3273c6f772))
* **grib:** serve an old run that lacks files at the first scan ([#1774](https://github.com/mrauhala/meteocore/issues/1774)) ([aac04ee](https://github.com/mrauhala/meteocore/commit/aac04ee4734db9f9d26eeb475dfe855a42547111))
* **grib:** draw nodata for a level its step was published without ([#1777](https://github.com/mrauhala/meteocore/issues/1777)) ([23263d7](https://github.com/mrauhala/meteocore/commit/23263d708e048b50bd27ebecda779efa2952e9ce))


### Performance Improvements

* **ds-render:** map each axis once in the WMS meta-tile assembly ([#1643](https://github.com/mrauhala/meteocore/issues/1643)) ([3444961](https://github.com/mrauhala/meteocore/commit/3444961286822da19cfe407fd55fdcb4b7f1a960))
* **engine-zarr:** reserve known block and stored sizes for a cold chunk, so concurrent tiles fit ([#1638](https://github.com/mrauhala/meteocore/issues/1638)) ([adecdad](https://github.com/mrauhala/meteocore/commit/adecdad3e7f36a87fa79e527412d3f639deddab8))
* **ds-core:** sample the projection grid a row at a time ([#1644](https://github.com/mrauhala/meteocore/issues/1644)) ([b564392](https://github.com/mrauhala/meteocore/commit/b56439205b66644dddd32e4c960273cd024d82bd))
* **ds-render:** follow colour runs by the block in the PNG8 encoder ([#1645](https://github.com/mrauhala/meteocore/issues/1645)) ([f83f053](https://github.com/mrauhala/meteocore/commit/f83f0537460738ed456d511cce3248410088110c))
* **ds-render:** assemble a meta-tiled PNG a line at a time into the encoder ([#1671](https://github.com/mrauhala/meteocore/issues/1671)) ([fd5656f](https://github.com/mrauhala/meteocore/commit/fd5656f837c3c00ea1d4cee272da5d7ab7c93aab))
* **render:** render each uncached meta-tile once across concurrent requests ([#1714](https://github.com/mrauhala/meteocore/issues/1714)) ([6a5afd1](https://github.com/mrauhala/meteocore/commit/6a5afd1976c0991654a89ae6f6bdfd27d62143b9))
* **ds-3dtiles:** march all isosurface shells in one traversal ([#1741](https://github.com/mrauhala/meteocore/issues/1741)) ([0291d1b](https://github.com/mrauhala/meteocore/commit/0291d1bfdad9f722ff9862a41a0a2234964a3c15))
* **ds-3dtiles:** quantize mesh attributes with KHR_mesh_quantization ([#1753](https://github.com/mrauhala/meteocore/issues/1753)) ([f6fb2ea](https://github.com/mrauhala/meteocore/commit/f6fb2ea650103c8a521c1a3271b716f274140fca))

## [0.16.0](https://github.com/mrauhala/meteocore/compare/v0.15.0...v0.16.0) (2026-11-30)


### Features

* **memory:** [memory.caches] as the one home for cache and budget sizes ([#1463](https://github.com/mrauhala/meteocore/issues/1463)) ([39103c3](https://github.com/mrauhala/meteocore/commit/39103c30b2cdb3ff479342054021617d7dfaa9d8))
* **memory:** re-plan tick and memory pressure valve ([#1465](https://github.com/mrauhala/meteocore/issues/1465)) ([151577a](https://github.com/mrauhala/meteocore/commit/151577a0403ce9dc3a77ea6ac9ef3bb5fc579932))
* **memory:** cache miss cost, ghost rings for every planned cache, value per byte ([#1467](https://github.com/mrauhala/meteocore/issues/1467)) ([43bb561](https://github.com/mrauhala/meteocore/commit/43bb5612285e3d2d7169483b44635cf5ab2212bd))
* **memory:** elastic memory between caches, report only ([#1472](https://github.com/mrauhala/meteocore/issues/1472)) ([a4b1d77](https://github.com/mrauhala/meteocore/commit/a4b1d778effbb1a235db750b58df9a797d6ecbd6))
* **memory:** apply elastic memory behind [memory] elastic ([#1473](https://github.com/mrauhala/meteocore/issues/1473)) ([858fbf9](https://github.com/mrauhala/meteocore/commit/858fbf9a119a5bbf183021f3b01cc3a856ebbfff))
* **memory:** keep floors and tier-2 reclaim for elastic memory ([#1475](https://github.com/mrauhala/meteocore/issues/1475)) ([10072a6](https://github.com/mrauhala/meteocore/commit/10072a60575ee989da21f8c87f125f949b9565f4))
* **tiles,maps:** serve the legends of a tiles-only raster collection at the shared root ([#1541](https://github.com/mrauhala/meteocore/issues/1541)) ([bad67f6](https://github.com/mrauhala/meteocore/commit/bad67f6a979b0f5e178dfb5a994a401593b7f265))
* **edr:** route trajectory queries under a model run instance ([#1544](https://github.com/mrauhala/meteocore/issues/1544)) ([92a19b3](https://github.com/mrauhala/meteocore/commit/92a19b33774f673d3f07ae6e1cf7f92d866c4ee0))
* **server:** serve at once and publish each collection as it loads ([#1561](https://github.com/mrauhala/meteocore/issues/1561)) ([06a8082](https://github.com/mrauhala/meteocore/commit/06a8082c4962b61d8d3d6db41c0b251ac6ee25bc))
* **alerts:** alert when WMS refuses most of a collection's GetMaps ([#1600](https://github.com/mrauhala/meteocore/issues/1600)) ([482b83b](https://github.com/mrauhala/meteocore/commit/482b83be286c301cd857cba30ceff56bdce9981f))
* **grib:** keep the catalog in state_dir so a restart fetches no index file it already has ([#1605](https://github.com/mrauhala/meteocore/issues/1605)) ([845934c](https://github.com/mrauhala/meteocore/commit/845934c0cb30595fd8afbb6a4848130252deae3d))


### Bug Fixes

* **wms:** bound LAYERS and QUERY_LAYERS lists before resolving names ([#1486](https://github.com/mrauhala/meteocore/issues/1486)) ([136e368](https://github.com/mrauhala/meteocore/commit/136e3680233d952c57fd025fdf7a92755b07f152))
* **edr:** bound events answers by coverages and admit HTML pages before building them ([#1487](https://github.com/mrauhala/meteocore/issues/1487)) ([07e738b](https://github.com/mrauhala/meteocore/commit/07e738b067cd7fa971852d9159777013c28079eb))
* **edr:** answer a non-ASCII character in the position keyword with a 400, not a panic ([#1502](https://github.com/mrauhala/meteocore/issues/1502)) ([2ae6af2](https://github.com/mrauhala/meteocore/commit/2ae6af22e96f754835afb19accd1d34a230620c8))
* **alerts:** count only server-side WMS error tiles in WmsErrorTiles ([#1503](https://github.com/mrauhala/meteocore/issues/1503)) ([dc1790d](https://github.com/mrauhala/meteocore/commit/dc1790d1ff4ccdaf7cc44c506e3c70e0752ac86a))
* **edr:** accept standard WKT spacing in area polygons ([#1505](https://github.com/mrauhala/meteocore/issues/1505)) ([41cb2ab](https://github.com/mrauhala/meteocore/commit/41cb2abf4f509f8dad766aeae002cb13e51eee2b))
* **engine-bufr:** write EDR values as their shortest f32 text ([#1507](https://github.com/mrauhala/meteocore/issues/1507)) ([0410574](https://github.com/mrauhala/meteocore/commit/041057440364d28fb67029feaf2196981d7b620c))
* **server:** register PVOL radar sites that appear after load, local sources included ([#1508](https://github.com/mrauhala/meteocore/issues/1508)) ([526977c](https://github.com/mrauhala/meteocore/commit/526977c6f58afb7d5c6955e117678d1708e5a290))
* **engine-odim:** fail ODIM composite requests on a failed store read, never a null timestep or the error tile ([#1510](https://github.com/mrauhala/meteocore/issues/1510)) ([9725f8c](https://github.com/mrauhala/meteocore/commit/9725f8cf681a3886429fcf95bb30893d24059d17))
* **edr:** match parameter-name by the shared rule on GRIB, PVOL, PostGIS and Satellite ([#1509](https://github.com/mrauhala/meteocore/issues/1509)) ([20ebbce](https://github.com/mrauhala/meteocore/commit/20ebbce29b5ca83409cfeedef41961415c7b6c39))
* **postgis:** parse area polygons before any SQL ([#1512](https://github.com/mrauhala/meteocore/issues/1512)) ([406ed3f](https://github.com/mrauhala/meteocore/commit/406ed3ff36b46b81b650f8c8eb07e0fc719532b1))
* **edr:** answer a GRIB, Zarr or QueryData collection without data with 404, not 500 ([#1513](https://github.com/mrauhala/meteocore/issues/1513)) ([081b3ce](https://github.com/mrauhala/meteocore/commit/081b3cedaab950df03031065f36ba0b68b698563))
* **server:** list a PVOL site whose volumes left the catalog as degraded in /health ([#1518](https://github.com/mrauhala/meteocore/issues/1518)) ([89a9976](https://github.com/mrauhala/meteocore/commit/89a99763aa04653b377b7cfa8c842d2b399dd219))
* **wms:** give the root layer a whole-globe box and percent-encode LegendURL names ([#1519](https://github.com/mrauhala/meteocore/issues/1519)) ([2da6fa0](https://github.com/mrauhala/meteocore/commit/2da6fa0be7e0cc68c71561877c48f603475782f8))
* **edr:** bound PostGIS stations and BUFR area answers by the 100 000-coverage cap ([#1514](https://github.com/mrauhala/meteocore/issues/1514)) ([8f218e0](https://github.com/mrauhala/meteocore/commit/8f218e0d22478c303d483b8971005bcc9bf1f36b))
* **wms:** draw the nearest level for an ELEVATION between levels ([#1521](https://github.com/mrauhala/meteocore/issues/1521)) ([3f54a3b](https://github.com/mrauhala/meteocore/commit/3f54a3b53c1338a8415a1eb63470d8f53499a3f3))
* **postgis:** read an unsettled lightning frame again when a refresh brings a newer strike ([#1524](https://github.com/mrauhala/meteocore/issues/1524)) ([e827ff3](https://github.com/mrauhala/meteocore/commit/e827ff36e318c7b80bdd4339631e06136211aa3c))
* **wms:** log internal errors once and answer GRIB and ODIM map data faults as server errors ([#1526](https://github.com/mrauhala/meteocore/issues/1526)) ([cbe0d50](https://github.com/mrauhala/meteocore/commit/cbe0d50b0bd7af428ee232eec8326d2609d70df7))
* **wms:** draw a DIM_REFERENCE_TIME run exactly, by the rule Maps and Tiles use ([#1529](https://github.com/mrauhala/meteocore/issues/1529)) ([1b79ff0](https://github.com/mrauhala/meteocore/commit/1b79ff060cd33bcb2e6bb9451b643b5f0e4571f4))
* **geotiff:** answer a store that stays unavailable with 503 SourceUnavailable ([#1531](https://github.com/mrauhala/meteocore/issues/1531)) ([25bb1f4](https://github.com/mrauhala/meteocore/commit/25bb1f4ffdcdc1f5585c8cc58faaa073cbc2ad40))
* **maps,tiles:** percent-encode style names and collection ids in style links ([#1533](https://github.com/mrauhala/meteocore/issues/1533)) ([c8fb919](https://github.com/mrauhala/meteocore/commit/c8fb9190810032893ce2a1767c3ea64a6f55fccc))
* **maps:** size a center map from the native cell at the centre outside the storage CRS ([#1537](https://github.com/mrauhala/meteocore/issues/1537)) ([8df3c91](https://github.com/mrauhala/meteocore/commit/8df3c914d800c9af2513577f725164f97a76d779))
* **render:** draw a style range given high to low as its palette reversed ([#1539](https://github.com/mrauhala/meteocore/issues/1539)) ([0e1b087](https://github.com/mrauhala/meteocore/commit/0e1b087b2d111d4ced2af9926dbe41692d200bcd))
* **geotiff:** answer EDR areas and positions across the antimeridian ([#1543](https://github.com/mrauhala/meteocore/issues/1543)) ([fcfe9e8](https://github.com/mrauhala/meteocore/commit/fcfe9e82eb9a4a622d6ece59f24dacba661ac1de))
* **proxy:** refuse a forwarded host longer than any DNS name ([#1545](https://github.com/mrauhala/meteocore/issues/1545)) ([bc5bcf8](https://github.com/mrauhala/meteocore/commit/bc5bcf8e56cd05f0fc62b0cfa58cac4754e70b51))
* **server:** answer a handler panic with a counted 500 instead of a dropped connection ([#1546](https://github.com/mrauhala/meteocore/issues/1546)) ([b8874af](https://github.com/mrauhala/meteocore/commit/b8874affed2abea67685659c305a6088b0f599de))
* **maps:** answer a projected box wholly outside its CRS with the empty map, as WMS does ([#1547](https://github.com/mrauhala/meteocore/issues/1547)) ([58d9820](https://github.com/mrauhala/meteocore/commit/58d982024e46f6f527758281017c4f3b431f7710))
* **http:** weak ETags, weak If-None-Match, EDR ETags hashed on the executor ([#1548](https://github.com/mrauhala/meteocore/issues/1548)) ([f3228d3](https://github.com/mrauhala/meteocore/commit/f3228d30074a4d5c53c612e433e0b3f159481393))
* **postgis:** end request statements at the request deadline and cancel them ([#1552](https://github.com/mrauhala/meteocore/issues/1552)) ([038f886](https://github.com/mrauhala/meteocore/commit/038f88623731d48c17a5b91b8707a852186e4e1b))
* **edr:** blank datetime is absent, oversize bodies are 400s, pages keep their length ([#1553](https://github.com/mrauhala/meteocore/issues/1553)) ([38792e7](https://github.com/mrauhala/meteocore/commit/38792e793fea68f3551432e75c0d31d18a97c6b9))
* **geotiff:** draw maps in the raster's own longitude frame ([#1550](https://github.com/mrauhala/meteocore/issues/1550)) ([d5d9d80](https://github.com/mrauhala/meteocore/commit/d5d9d807d003aa2797280c173a5ea1e98f450342))
* **wms:** a world copy of an EPSG:3857 view assembles the view's pixels ([#1554](https://github.com/mrauhala/meteocore/issues/1554)) ([1fc3005](https://github.com/mrauhala/meteocore/commit/1fc3005f7cc6f4e0de251e8894af9bc161c4577a))
* **edr:** nowcast datetime lists, Zarr position budget, BUFR decimals, derived names ([#1555](https://github.com/mrauhala/meteocore/issues/1555)) ([6daa91b](https://github.com/mrauhala/meteocore/commit/6daa91b41228ff2279f4d9171a05b37dd6effcad))
* **grib:** keep the run that covers the horizon while a new run publishes ([#1563](https://github.com/mrauhala/meteocore/issues/1563)) ([9d1f261](https://github.com/mrauhala/meteocore/commit/9d1f261b63e631a7c097261f99104421a03ac6f7))
* **storage:** back off an S3 bucket on 503 SlowDown as an HTTP host on 429 ([#1566](https://github.com/mrauhala/meteocore/issues/1566)) ([64883ac](https://github.com/mrauhala/meteocore/commit/64883acee57973fb1ac2c5f24bb8f5930416e738))
* **storage:** cap whole-object reads on the GET itself and reserve their buffers fallibly ([#1571](https://github.com/mrauhala/meteocore/issues/1571)) ([80ed2b4](https://github.com/mrauhala/meteocore/commit/80ed2b44ab2a4005ed96fe6149d2497e2d9c3e1f))
* **cap:** bound what one CAP document may derive in the catalog ([#1572](https://github.com/mrauhala/meteocore/issues/1572)) ([e5876e4](https://github.com/mrauhala/meteocore/commit/e5876e421405b265624735af71c1408de18f2b72))
* **api:** bound /items property filters and /collections search terms per request ([#1573](https://github.com/mrauhala/meteocore/issues/1573)) ([44c6f80](https://github.com/mrauhala/meteocore/commit/44c6f8056f3e069e485090d49d96cb3d38a46eb6))
* **3dtiles:** admit voxel content like points and meshes and key it on the selected volume ([#1575](https://github.com/mrauhala/meteocore/issues/1575)) ([8c084f7](https://github.com/mrauhala/meteocore/commit/8c084f7d0ba74d807a919d4d46917a84699bbeb1))
* **station-grid:** bound pool work to requests still waiting for it ([#1576](https://github.com/mrauhala/meteocore/issues/1576)) ([420f99b](https://github.com/mrauhala/meteocore/commit/420f99b159faae2c66926c753e8caf87687f4d93))
* **sources:** bound the bytes STAC, CAP feed and WIS2 downloads hold ([#1577](https://github.com/mrauhala/meteocore/issues/1577)) ([3f8513a](https://github.com/mrauhala/meteocore/commit/3f8513aaed288c098bd3756e4c25aebfc5b98aa3))
* **wis2:** bind duplicate suppression, deletions and CAP revisions to the topic centre-id ([#1579](https://github.com/mrauhala/meteocore/issues/1579)) ([f22f211](https://github.com/mrauhala/meteocore/commit/f22f211927747766b5bc84ae68df19da2f1b9418))
* **render:** bound vector renders by the request deadline and their size ([#1581](https://github.com/mrauhala/meteocore/issues/1581)) ([dcf5c12](https://github.com/mrauhala/meteocore/commit/dcf5c121adb6aa85fd9f0860bf4aa4aaf03fadd3))
* **postgis:** end map-layer fills with the render that started them ([#1582](https://github.com/mrauhala/meteocore/issues/1582)) ([1627e2a](https://github.com/mrauhala/meteocore/commit/1627e2a78f2f18f6c4cb726eaef3252fa598906f))
* **server:** refuse an empty admin token and bound request labels and log fields ([#1583](https://github.com/mrauhala/meteocore/issues/1583)) ([8484168](https://github.com/mrauhala/meteocore/commit/848416833b2b4e2a74d9a3c80db76c5ec3e234f8))
* **server:** bound connection header reads and idle time on the listener ([#1585](https://github.com/mrauhala/meteocore/issues/1585)) ([6e3554b](https://github.com/mrauhala/meteocore/commit/6e3554ba5b750b3d7697ba662dc4eeb4cd1de4cd))
* **bufr:** bound descriptor expansion and decoded values per message and payload ([#1587](https://github.com/mrauhala/meteocore/issues/1587)) ([f3d6b3d](https://github.com/mrauhala/meteocore/commit/f3d6b3d8977dc94cfa22c0eafca56e159972b44b))
* **nowcast:** bound cell association work per generation ([#1589](https://github.com/mrauhala/meteocore/issues/1589)) ([615cf02](https://github.com/mrauhala/meteocore/commit/615cf02fe45bb78ff773ab49b327344db844e988))
* **grib:** check CCSDS parameters and decoded size before a full decode ([#1591](https://github.com/mrauhala/meteocore/issues/1591)) ([d894034](https://github.com/mrauhala/meteocore/commit/d894034c0a1eed560614a713b5abd9461e21ea78))
* **zarr:** bound coordinate reads, Blosc headers and Icechunk metadata ([#1592](https://github.com/mrauhala/meteocore/issues/1592)) ([80da9b7](https://github.com/mrauhala/meteocore/commit/80da9b797436051025f08acbd9f496785fc630b7))
* **gridded:** check metadata-declared sizes before reads and decodes ([#1593](https://github.com/mrauhala/meteocore/issues/1593)) ([95ade92](https://github.com/mrauhala/meteocore/commit/95ade926decee7d0f2daab40a892a9bbe234851a))
* **local-files:** stop reading local files past their current length ([#1594](https://github.com/mrauhala/meteocore/issues/1594)) ([cb53d8f](https://github.com/mrauhala/meteocore/commit/cb53d8fb5d33afef989d854f4e7d3f72ea6ded54))
* **grib:** build libaec 1.1.8 from a vendored libaec-sys ([#1595](https://github.com/mrauhala/meteocore/issues/1595)) ([6e50745](https://github.com/mrauhala/meteocore/commit/6e50745d0983ac46f8095456025023abb4258238))
* **grib:** read no index of a run max_runs does not keep on a quiet poll ([#1597](https://github.com/mrauhala/meteocore/issues/1597)) ([0cf8bf6](https://github.com/mrauhala/meteocore/commit/0cf8bf6675d57afccece98f7c1ca01c9f218185a))
* **geotiff:** keep the poll interval when a listing finds no file ([#1598](https://github.com/mrauhala/meteocore/issues/1598)) ([c83917d](https://github.com/mrauhala/meteocore/commit/c83917dfdd701414181caacb4831422f788f2458))
* **odim:** draw an empty map for a radar site whose volumes left the catalog ([#1599](https://github.com/mrauhala/meteocore/issues/1599)) ([87fa568](https://github.com/mrauhala/meteocore/commit/87fa5687b02dd06adcefa1434c7f1dc4a58ab62c))
* **listener:** bound stalled writes, request bodies, HTTP/2 streams and connections ([#1601](https://github.com/mrauhala/meteocore/issues/1601)) ([8a0e926](https://github.com/mrauhala/meteocore/commit/8a0e926cbec2afef956c608a7150c4ddbf39dbbb))


### Performance Improvements

* **edr:** draw the cross-section PNG on the query executor ([#1504](https://github.com/mrauhala/meteocore/issues/1504)) ([dba1058](https://github.com/mrauhala/meteocore/commit/dba105887e9e66a9c92962a88c439484db8822e7))
* **odim,querydata:** keep RasterInfo as a snapshot built with the catalog ([#1525](https://github.com/mrauhala/meteocore/issues/1525)) ([aacfea9](https://github.com/mrauhala/meteocore/commit/aacfea9a34d83c6b242e436b409a43f363b5a52a))
* **edr:** read GeoTIFF and ODIM composite frames a few at a time ([#1527](https://github.com/mrauhala/meteocore/issues/1527)) ([a1af6ce](https://github.com/mrauhala/meteocore/commit/a1af6ce9d8144a285f419dfaae34105632cd9e26))
* **wms:** cache GetCapabilities per base URL and gzip it once ([#1535](https://github.com/mrauhala/meteocore/issues/1535)) ([b23b785](https://github.com/mrauhala/meteocore/commit/b23b7856c7aab06825e457ca4bdd13d7c9b82554))
* **edr:** answer a datetime list's instants a few at a time ([#1536](https://github.com/mrauhala/meteocore/issues/1536)) ([3ab2486](https://github.com/mrauhala/meteocore/commit/3ab24864474dd1bba7219a3711ab18d29207849a))
* **resample:** refine only the cells near a pole on a periodic projection grid ([#1551](https://github.com/mrauhala/meteocore/issues/1551)) ([466b57a](https://github.com/mrauhala/meteocore/commit/466b57a246b988e502522b7d896f1292fcd0a5d5))
* **edr:** serve parameter descriptions from a snapshot built where they change ([#1556](https://github.com/mrauhala/meteocore/issues/1556)) ([051086a](https://github.com/mrauhala/meteocore/commit/051086a93ec0637856a7f81c2b24cad191712f83))

## [0.15.0](https://github.com/mrauhala/meteocore/compare/v0.14.0...v0.15.0) (2026-11-11)


### Features

* **cache:** engines publish cache demand; the plan suggests sizes and warns below it ([#1372](https://github.com/mrauhala/meteocore/issues/1372)) ([a73cc0d](https://github.com/mrauhala/meteocore/commit/a73cc0d430b36e9637e2b2017bfd05d690c13701))
* **cache:** resize caches and budgets in place; a reload resizes instead of rebuilding ([#1374](https://github.com/mrauhala/meteocore/issues/1374)) ([3c2d472](https://github.com/mrauhala/meteocore/commit/3c2d472a63eabada86b97fcd3189c11e09ea4b89))
* **cache:** fit every cache and budget to the memory total, reported next to its configured size ([#1384](https://github.com/mrauhala/meteocore/issues/1384)) ([007162a](https://github.com/mrauhala/meteocore/commit/007162aef474735630de5957c782cb2831cdc781))
* **ops:** ship Prometheus alert rules for stale collections and errors ([#1385](https://github.com/mrauhala/meteocore/issues/1385)) ([794d07d](https://github.com/mrauhala/meteocore/commit/794d07de1ee392a377e411f2f215e47d0efe3bbe))
* **engine-nowcast:** score skill at +30 and +60 min against persistence ([#1392](https://github.com/mrauhala/meteocore/issues/1392)) ([a4b581c](https://github.com/mrauhala/meteocore/commit/a4b581c79b94361c10c215d7f8e70a2772259d97))
* **server:** allow for each feed's delivery delay in CollectionStale ([#1393](https://github.com/mrauhala/meteocore/issues/1393)) ([ddcf82f](https://github.com/mrauhala/meteocore/commit/ddcf82fad6e2d3ca2efd71baf50053bc7b81c3b2))
* **engine-odim:** PVOL scan and catalog metrics, per-site data age ([#1397](https://github.com/mrauhala/meteocore/issues/1397)) ([e1c0db3](https://github.com/mrauhala/meteocore/commit/e1c0db3f69044d994d4dabf90ba9d0323a2e1c2f))
* **cache:** [memory] mode = "auto" applies the memory plan, counting what caches cannot shrink yet ([#1396](https://github.com/mrauhala/meteocore/issues/1396)) ([48bb3e9](https://github.com/mrauhala/meteocore/commit/48bb3e9dbee3257373be79962b4ef78556964035))
* **core:** honour X-Forwarded-Prefix in self-links ([#1404](https://github.com/mrauhala/meteocore/issues/1404)) ([12de2c0](https://github.com/mrauhala/meteocore/commit/12de2c053cd6348ecef96be92344b1efba58159e))
* **preview:** EDR parameters and click-to-query for collections without map tiles ([#1429](https://github.com/mrauhala/meteocore/issues/1429)) ([2310dd9](https://github.com/mrauhala/meteocore/commit/2310dd9492e70266fe2759cc1e2f7c50777886bb))
* **wms:** hint at the intended layer in LayerNotDefined errors ([#1439](https://github.com/mrauhala/meteocore/issues/1439)) ([dfb11e0](https://github.com/mrauhala/meteocore/commit/dfb11e00b357039b8cc93aac3c8fad0c2055970d))
* **edr:** fit gridded area answers to the value budget instead of 256 cells per axis ([#1444](https://github.com/mrauhala/meteocore/issues/1444)) ([a4acd55](https://github.com/mrauhala/meteocore/commit/a4acd5589e619481159f6859eb7abc6a4ac464b3))
* **postgis:** serve events as Features items with keyset cursor paging ([#1445](https://github.com/mrauhala/meteocore/issues/1445)) ([0ef74e9](https://github.com/mrauhala/meteocore/commit/0ef74e97a02006dd4eea191e132fb5489e87fbe2))
* **wind:** turn grid-relative u/v to true north for wind direction on projected grids ([#1449](https://github.com/mrauhala/meteocore/issues/1449)) ([60acf89](https://github.com/mrauhala/meteocore/commit/60acf8923ce2616fd247722b1fd302b45689a6df))
* **maps:** select a model run with subset=reference_time on maps and map tiles ([#1450](https://github.com/mrauhala/meteocore/issues/1450)) ([13d6656](https://github.com/mrauhala/meteocore/commit/13d6656cfb1fe3b6b0474a399679f505f89909fc))
* **period:** rolling-window period products, radar rain accumulation first ([#1458](https://github.com/mrauhala/meteocore/issues/1458)) ([169d8c8](https://github.com/mrauhala/meteocore/commit/169d8c86f1689ccd9f39294211d4cc5e5249ff9a))
* **maps:** contour line styles with built-in isobars, isotherms and height contours ([#1457](https://github.com/mrauhala/meteocore/issues/1457)) ([b398cf5](https://github.com/mrauhala/meteocore/commit/b398cf5fe3b28a38dfe4a730522479223653a3c7))


### Bug Fixes

* **engine-grib:** a truncated or corrupt message is a decode error, not a grib panic ([#1382](https://github.com/mrauhala/meteocore/issues/1382)) ([b768e04](https://github.com/mrauhala/meteocore/commit/b768e046d7355025004583a4e1068ff5b3d34458))
* **errors:** one DataServerError classification decides every API's status ([#1383](https://github.com/mrauhala/meteocore/issues/1383)) ([e46c169](https://github.com/mrauhala/meteocore/commit/e46c169105ac6550e21769ecbbe919c0b62cc567))
* **engine-grib:** end each wgrib2 message where the next index record starts ([#1391](https://github.com/mrauhala/meteocore/issues/1391)) ([fc9ca25](https://github.com/mrauhala/meteocore/commit/fc9ca256a41702fe51726053a40ff7e92d078de0))
* **engine-geotiff:** bound STAC load waits by the request deadline and start no work past it ([#1394](https://github.com/mrauhala/meteocore/issues/1394)) ([a6761f1](https://github.com/mrauhala/meteocore/commit/a6761f1853fb3c52a84fc04a1edea2026e55c386))
* **edr:** always report the served steps on an area or radius t axis ([#1413](https://github.com/mrauhala/meteocore/issues/1413)) ([c40dc10](https://github.com/mrauhala/meteocore/commit/c40dc10406c30df19bc4a3c636f6907c4d7871ba))
* **geotiff:** list a STAC collection's last hour at startup ([#1416](https://github.com/mrauhala/meteocore/issues/1416)) ([1436331](https://github.com/mrauhala/meteocore/commit/1436331acdbeb4b147bbe298f43930f883014247))
* **server:** keep the reload lock until the reload ends when a client disconnects ([#1417](https://github.com/mrauhala/meteocore/issues/1417)) ([45d880b](https://github.com/mrauhala/meteocore/commit/45d880b6fe5647aef5187d6ca1eecad882af527a))
* **cache:** pin a map response only when it draws the time requested ([#1420](https://github.com/mrauhala/meteocore/issues/1420)) ([fa0b3c7](https://github.com/mrauhala/meteocore/commit/fa0b3c7548224bfa339928e0fa773ab4f902c3f3))
* **engine-geotiff:** stop installing a STAC listing cut by its page or time cap ([#1419](https://github.com/mrauhala/meteocore/issues/1419)) ([f587de0](https://github.com/mrauhala/meteocore/commit/f587de095b20aaa02a0349777f90de316606d9bf))
* **odim:** read a volume the catalog leaves out only once ([#1423](https://github.com/mrauhala/meteocore/issues/1423)) ([89653e3](https://github.com/mrauhala/meteocore/commit/89653e3de9b278b0451b12b397f78248b976b51b))
* **geotiff:** open-ended STAC windows and circuit breaker scope ([#1426](https://github.com/mrauhala/meteocore/issues/1426)) ([76d2215](https://github.com/mrauhala/meteocore/commit/76d221554faebb43346d44553e2a2095c7cbe914))
* **geotiff:** STAC raster info keeps its CRS and grid after the first poll ([#1428](https://github.com/mrauhala/meteocore/issues/1428)) ([7dc913e](https://github.com/mrauhala/meteocore/commit/7dc913e794ef2f38c3105055644f6daf65c744d0))
* **cache:** pin a map frame only from a fixed run, and a lightning frame only once settled ([#1430](https://github.com/mrauhala/meteocore/issues/1430)) ([a862c4a](https://github.com/mrauhala/meteocore/commit/a862c4a3904c719f0485549d5d7fd13fcdd225a7))
* **engines:** bound single-flight waits on another request's fill by the request deadline ([#1431](https://github.com/mrauhala/meteocore/issues/1431)) ([5786f16](https://github.com/mrauhala/meteocore/commit/5786f164ef03138b117cea597f0211a9d8fe31ea))
* **grib:** insert and keep each message-cache fill as one step ([#1433](https://github.com/mrauhala/meteocore/issues/1433)) ([bb2270c](https://github.com/mrauhala/meteocore/commit/bb2270c6fff5ce296af9a7e0de40cb0074bd2936))
* **edr:** answer a z list in the axis order, each level once ([#1443](https://github.com/mrauhala/meteocore/issues/1443)) ([e93ba84](https://github.com/mrauhala/meteocore/commit/e93ba84268e2d6f9aa6bf1094cc0dd36d910e07c))
* **geotiff:** answer EDR area on a projected source as a regular CRS84 grid ([#1441](https://github.com/mrauhala/meteocore/issues/1441)) ([9268c69](https://github.com/mrauhala/meteocore/commit/9268c6952669e0a757d99ab666a4e215930c8adf))
* **wms:** answer GetLegendGraphic for an unknown parameter layer with LayerNotDefined ([#1447](https://github.com/mrauhala/meteocore/issues/1447)) ([c8f6e0d](https://github.com/mrauhala/meteocore/commit/c8f6e0de53a4e9f2298be9b0dd97fcdba8c2315f))
* **postgis:** order by the table's columns, answer a statement timeout 503 ([#1448](https://github.com/mrauhala/meteocore/issues/1448)) ([c50fbe8](https://github.com/mrauhala/meteocore/commit/c50fbe8fa2660f07f9a6c974636ee059befae74a))


### Performance Improvements

* **engine-zarr:** fetch a query's cold Icechunk inner chunks together and bound the preload ([#1388](https://github.com/mrauhala/meteocore/issues/1388)) ([3b627fe](https://github.com/mrauhala/meteocore/commit/3b627feef192025fc35fd57f8241fa5ebda2cfb6))
* **engine-grib:** read the next steps of a map animation ahead into the message cache ([#1386](https://github.com/mrauhala/meteocore/issues/1386)) ([f51dfb8](https://github.com/mrauhala/meteocore/commit/f51dfb81786420c966a14e017ed939fb2bf68c63))

## [0.14.0](https://github.com/mrauhala/meteocore/compare/v0.13.0...v0.14.0) (2026-10-30)


### Features

* **helm:** Helm chart for Kubernetes, published to ghcr.io and GitHub Pages ([#1366](https://github.com/mrauhala/meteocore/issues/1366)) ([54e43b2](https://github.com/mrauhala/meteocore/commit/54e43b2acfff67d03da7a92c5688cd8f6210d3bd))

## [0.13.0](https://github.com/mrauhala/meteocore/compare/v0.12.0...v0.13.0) (2026-10-29)


### Features

* **units:** match units in any spelling, and style defaults for MEPS NetCDF ([#1145](https://github.com/mrauhala/meteocore/issues/1145)) ([0f39df9](https://github.com/mrauhala/meteocore/commit/0f39df9c6f6ea0ab3292c8cb7d5cf95a6ccac88a))
* **engine-netcdf:** EDR position, area and radius, GetFeatureInfo and derived wind speed ([#1153](https://github.com/mrauhala/meteocore/issues/1153)) ([561ca68](https://github.com/mrauhala/meteocore/commit/561ca68b7d861bee194ea33a2117a99c01299f48))
* **engine-netcdf:** pressure levels as a vertical axis ([#1163](https://github.com/mrauhala/meteocore/issues/1163)) ([bb27a4d](https://github.com/mrauhala/meteocore/commit/bb27a4d8c9b74e369e9ca6b41b5cc13a0293c52a))
* **api-common:** collection pages with structured metadata, a parameter table and plain labels ([#1176](https://github.com/mrauhala/meteocore/issues/1176)) ([f616f2b](https://github.com/mrauhala/meteocore/commit/f616f2b045db9f259be89e56e39561f267b27838))
* **api-common:** compact HTML collection catalog with title order, fixed fact slots and sortby ([#1177](https://github.com/mrauhala/meteocore/issues/1177)) ([c54fcaf](https://github.com/mrauhala/meteocore/commit/c54fcaf6ad2ea3e25f02b9b5917290519a5314da))
* **api-wms:** GetMap and GetFeatureInfo with up to 5 layers ([#1186](https://github.com/mrauhala/meteocore/issues/1186)) ([288bc45](https://github.com/mrauhala/meteocore/commit/288bc45dfa1f744745421baf98f53ac1d683fadc))
* **engine-netcdf:** polar stereographic, LAEA and transverse Mercator grid mappings ([#1193](https://github.com/mrauhala/meteocore/issues/1193)) ([c819d30](https://github.com/mrauhala/meteocore/commit/c819d304657060d0d7bc0c47fdba8dae25e17d8a))
* **api-features:** readable feature labels, guided query builder and related links in HTML ([#1199](https://github.com/mrauhala/meteocore/issues/1199)) ([ad37765](https://github.com/mrauhala/meteocore/commit/ad377654330d672025283ee51ce01ed91a086160))
* **engine-postgis:** station collections as a map layer, markers coloured by value ([#1203](https://github.com/mrauhala/meteocore/issues/1203)) ([b25e291](https://github.com/mrauhala/meteocore/commit/b25e29125db0e27a53ab5c5f3bfa5914b4a8a09e))
* **geo:** exact Krüger-series Transverse Mercator ([#1202](https://github.com/mrauhala/meteocore/issues/1202)) ([ea32684](https://github.com/mrauhala/meteocore/commit/ea32684a18c7925dcdd78fccc470cb6d964a840f))
* **engine-station-grid:** grid station observations on the fly for maps and EDR ([#1205](https://github.com/mrauhala/meteocore/issues/1205)) ([608cce6](https://github.com/mrauhala/meteocore/commit/608cce66d3f83b109c294c160a55ca7a2e65cb4a))
* **satellite:** GK2A AMI full disk with CGMS navigation ([#912](https://github.com/mrauhala/meteocore/issues/912)) ([3be47da](https://github.com/mrauhala/meteocore/commit/3be47daf7a8a2a7d30c101074840c61f26ab3cd2))
* **engine-postgis:** per-parameter valid_range and missing_values sentinels ([#1214](https://github.com/mrauhala/meteocore/issues/1214)) ([9d135ea](https://github.com/mrauhala/meteocore/commit/9d135eae6ddf332d39f0c7b16719b78a6cc51887))
* **station-map:** station symbol map layers for CSV and BUFR collections ([#1223](https://github.com/mrauhala/meteocore/issues/1223)) ([ee8b6fe](https://github.com/mrauhala/meteocore/commit/ee8b6fe479fc3001164f4d680c705ccaa6b04f03))
* **workbench:** apply map controls at once and swap frames without flashing ([#1224](https://github.com/mrauhala/meteocore/issues/1224)) ([87fdcfd](https://github.com/mrauhala/meteocore/commit/87fdcfd648db08fb6c5af2024c1d8e554e03745b))
* **workbench:** time bar, animation and WMS draw mode for the collection map ([#1225](https://github.com/mrauhala/meteocore/issues/1225)) ([93d4735](https://github.com/mrauhala/meteocore/commit/93d4735afa4db79d669be6e19b76063b205bfb78))
* **workbench:** map-first collection map with floating panels, theme tokens and cacheable assets ([#1226](https://github.com/mrauhala/meteocore/issues/1226)) ([d8b18ac](https://github.com/mrauhala/meteocore/commit/d8b18ac56c3a25d6242eaed19725fda1267f0297))
* **workbench:** chips for every API, an Extent box and a request guide on the collection page ([#1231](https://github.com/mrauhala/meteocore/issues/1231)) ([b85d308](https://github.com/mrauhala/meteocore/commit/b85d3086255fe55f75c5ab5c19305247fc308bfe))
* **storage:** name the collection and source on object store retry logs ([#1234](https://github.com/mrauhala/meteocore/issues/1234)) ([b1278e5](https://github.com/mrauhala/meteocore/commit/b1278e54f0c0bcab4843e733ddc62cc3d731692f))
* **storage:** back off a throttling HTTP host as a whole on 429 ([#1236](https://github.com/mrauhala/meteocore/issues/1236)) ([8a32d40](https://github.com/mrauhala/meteocore/commit/8a32d40bf6848bcbe0d420b784ac67c792b26c84))
* **metadata:** native grid and resolution in collection descriptions ([#1239](https://github.com/mrauhala/meteocore/issues/1239)) ([081edcb](https://github.com/mrauhala/meteocore/commit/081edcb496a871094df74729facbec59207f48af))
* **grafana:** tabbed dashboard for Grafana 13 and a CI check that it queries every metric family ([#1232](https://github.com/mrauhala/meteocore/issues/1232)) ([0682788](https://github.com/mrauhala/meteocore/commit/0682788149caa4b489b3f926a628fdb36a65b568))
* **netcdf:** EDR trajectory and cube queries ([#1242](https://github.com/mrauhala/meteocore/issues/1242)) ([f2dee40](https://github.com/mrauhala/meteocore/commit/f2dee4073905baf951c0d961e13f3d4fe00b79d5))
* **geo:** earth figures, oblique stereographic, km axes and seam-aware grid extents ([#1244](https://github.com/mrauhala/meteocore/issues/1244)) ([08b3040](https://github.com/mrauhala/meteocore/commit/08b30408207bb9c514c4d00423ad77608002e246))
* **engine-netcdf:** discover remote files from THREDDS catalogs with catalog_url ([#1246](https://github.com/mrauhala/meteocore/issues/1246)) ([7bad19d](https://github.com/mrauhala/meteocore/commit/7bad19d720769fd84b4197ccd536caa08bda7f59))
* **engine-netcdf:** per-step precipitation from run-start accumulations ([#1245](https://github.com/mrauhala/meteocore/issues/1245)) ([5f6fcd7](https://github.com/mrauhala/meteocore/commit/5f6fcd763243b714714a7c845dedf31306f75dd0))
* **geo:** compute ODIM, GeoTIFF and QueryData grids on their earth figure ([#1250](https://github.com/mrauhala/meteocore/issues/1250)) ([e70a881](https://github.com/mrauhala/meteocore/commit/e70a8815f05fc20fc5e45cbe794d250025585ca5))
* **engine-netcdf:** serve curvilinear grids placed by 2-D latitude and longitude ([#1253](https://github.com/mrauhala/meteocore/issues/1253)) ([66e95f0](https://github.com/mrauhala/meteocore/commit/66e95f06bc46f6707ba96cdf84983ed8f8fc604d))
* **station-grid:** leave-one-out residuals as Features, with an RMSE gauge and panel ([#1252](https://github.com/mrauhala/meteocore/issues/1252)) ([1cb53ae](https://github.com/mrauhala/meteocore/commit/1cb53ae831673889a90b870e051dd159da81f9b1))
* **station-grid:** lapse-rate correction over a terrain, a land/sea mask and station exclusions ([#1254](https://github.com/mrauhala/meteocore/issues/1254)) ([77cad82](https://github.com/mrauhala/meteocore/commit/77cad82a9997cb75d5b129b16e6d9879654a5eb6))
* **edr:** admit every EDR response body through one memory budget ([#1259](https://github.com/mrauhala/meteocore/issues/1259)) ([c741909](https://github.com/mrauhala/meteocore/commit/c7419092b554d52460a89c2da154b0ed085f9363))
* **engine-netcdf:** read remote files through OPeNDAP ([#1265](https://github.com/mrauhala/meteocore/issues/1265)) ([6abd0d6](https://github.com/mrauhala/meteocore/commit/6abd0d6dbbf851dcd1310c3355de6ac3c24b07b2))
* **humidity:** derive relative humidity and dew point from their ingredients ([#1280](https://github.com/mrauhala/meteocore/issues/1280)) ([8012af6](https://github.com/mrauhala/meteocore/commit/8012af68d523151c10e9ea48592f07e1911094ba))
* **maps:** implement the OGC API - Maps Background class on maps and map tiles ([#1279](https://github.com/mrauhala/meteocore/issues/1279)) ([095f4b5](https://github.com/mrauhala/meteocore/commit/095f4b537602c5bbd965e3698b9babb79f922fc2))
* **netcdf:** one OPeNDAP request per EDR window across levels, and a read cap ([#1276](https://github.com/mrauhala/meteocore/issues/1276)) ([07d32bc](https://github.com/mrauhala/meteocore/commit/07d32bcacf7448822d01d64c2d857dd41224653b))
* **wms:** GetFeatureInfo for RGB composites, CAP alerts, storm cells and lightning ([#1286](https://github.com/mrauhala/meteocore/issues/1286)) ([da06f4a](https://github.com/mrauhala/meteocore/commit/da06f4afac8eec6700bfb3c1baf149842d8ca9a8))
* **server:** report every cache and budget with its size source at /admin/cache-plan ([#1324](https://github.com/mrauhala/meteocore/issues/1324)) ([e173e64](https://github.com/mrauhala/meteocore/commit/e173e6418eac4f007fffdc207e1916654ea73d21))
* **metrics:** meter memory held outside caches, budget peaks and the unmetered caches ([#1329](https://github.com/mrauhala/meteocore/issues/1329)) ([49962b9](https://github.com/mrauhala/meteocore/commit/49962b9b450cd313d5b1a2fcd69e480977f3c775))
* **ds-cache:** count evictions, turnover and ghost hits to tell when a cache thrashes ([#1330](https://github.com/mrauhala/meteocore/issues/1330)) ([0946a81](https://github.com/mrauhala/meteocore/commit/0946a817214be8b5111e1021e9c16d97855622fc))
* **ds-storage:** count 503 SlowDown and other retryable answers in /metrics ([#1347](https://github.com/mrauhala/meteocore/issues/1347)) ([910df9e](https://github.com/mrauhala/meteocore/commit/910df9e89a75876f6376a7e40f02c658b860526f))
* **collections:** WIS2 topic themes and a describedby link to the WCMP2 record ([#1360](https://github.com/mrauhala/meteocore/issues/1360)) ([5057bee](https://github.com/mrauhala/meteocore/commit/5057bee6fb1e3d3d550f804e17606716d7a7fb68))
* **wis2:** link the WCMP2 records WIS2 notifications name ([#1361](https://github.com/mrauhala/meteocore/issues/1361)) ([c817f28](https://github.com/mrauhala/meteocore/commit/c817f28d0b3ec75ea37eae2913032c11f311af6d))


### Bug Fixes

* **api-common:** JSON 400 for a repeated parameter on landing, conformance and collection routes and EDR queries ([#1124](https://github.com/mrauhala/meteocore/issues/1124)) ([692930a](https://github.com/mrauhala/meteocore/commit/692930ae65c153df9a262932cd1cad99c9afd64c))
* **discovery:** skip files inside hidden folders below the scanned base ([#1125](https://github.com/mrauhala/meteocore/issues/1125)) ([bf13057](https://github.com/mrauhala/meteocore/commit/bf130579de033b725209fb160a4e34603d829f4e))
* **core:** end the Transverse Mercator inverse at the poles and 50° from its meridian ([#1154](https://github.com/mrauhala/meteocore/issues/1154)) ([cbd03f5](https://github.com/mrauhala/meteocore/commit/cbd03f58bbae921ad83d643d5ca576cffb28a163))
* **preview:** phone layout, default parameter, served APIs and no dead switches in the map viewer ([#1157](https://github.com/mrauhala/meteocore/issues/1157)) ([3d0afd0](https://github.com/mrauhala/meteocore/commit/3d0afd0d120f2bd4d19c9cac080cfda4e4140437))
* **render:** draw a multi-parameter collection's default parameter with its own style on Maps, Tiles and WMS ([#1161](https://github.com/mrauhala/meteocore/issues/1161)) ([b371a61](https://github.com/mrauhala/meteocore/commit/b371a61684c1abc7ecf114281584f8c4da1d7e03))
* **api-common:** workbench layout for link tables, data tables, run cards and the phone shell ([#1162](https://github.com/mrauhala/meteocore/issues/1162)) ([c7bc53e](https://github.com/mrauhala/meteocore/commit/c7bc53e4f80334ff0e5b437e5810294b1a1fd11d))
* **api-common:** answer HTML requests' errors with workbench pages ([#1164](https://github.com/mrauhala/meteocore/issues/1164)) ([d17cc77](https://github.com/mrauhala/meteocore/commit/d17cc77026eb3999bfd47ef6760b5e598ca0e646))
* **engine-postgis:** end the advertised temporal extent at now ([#1175](https://github.com/mrauhala/meteocore/issues/1175)) ([b8a7a7c](https://github.com/mrauhala/meteocore/commit/b8a7a7c7123f9d84b584a9512fb8a652c1aa9f20))
* **api-3dtiles:** viewer fallback, CSP and per-quantity legends ([#1178](https://github.com/mrauhala/meteocore/issues/1178)) ([27db2b3](https://github.com/mrauhala/meteocore/commit/27db2b35b81e8ca4b20e7a99561e57e9cb9d1a0e))
* **api-edr:** query forms for EDR HTML links, paged HTML locations and data-first pages ([#1179](https://github.com/mrauhala/meteocore/issues/1179)) ([2d3f2f9](https://github.com/mrauhala/meteocore/commit/2d3f2f999571be7166394c4e25c2e1fe07f7e504))
* **api-common:** map preview names the parameter and time drawn; fix arrows, no-data and no-WebGL states ([#1180](https://github.com/mrauhala/meteocore/issues/1180)) ([0604ba5](https://github.com/mrauhala/meteocore/commit/0604ba558d30eecb887d9e5b47b8d1b15588782b))
* **api-wms:** default TRANSPARENT to FALSE, as WMS 1.3.0 specifies ([#1182](https://github.com/mrauhala/meteocore/issues/1182)) ([76d52b9](https://github.com/mrauhala/meteocore/commit/76d52b9cc223b7a1016706d976ac2d296c38c21c))
* **api-wms:** require VERSION on GetMap and GetFeatureInfo, as WMS 1.3.0 does ([#1184](https://github.com/mrauhala/meteocore/issues/1184)) ([d241b7d](https://github.com/mrauhala/meteocore/commit/d241b7d21f90e1e803f0392b65642668552663fd))
* **engine-querydata:** bound the projected map path by the grid's footprint ([#1187](https://github.com/mrauhala/meteocore/issues/1187)) ([aeaed0e](https://github.com/mrauhala/meteocore/commit/aeaed0e6c1dc84f354a15e48b20487561adf04f2))
* **engine-querydata:** render through the shared SourceGrid map, periodic for global lat/lon grids ([#1196](https://github.com/mrauhala/meteocore/issues/1196)) ([d10324b](https://github.com/mrauhala/meteocore/commit/d10324b2f2e5d015bdf893f2e191b15d65bb27fc))
* **engine-odim:** wait for a volume file's load off the runtime core and only until the deadline ([#1207](https://github.com/mrauhala/meteocore/issues/1207)) ([0c25ff7](https://github.com/mrauhala/meteocore/commit/0c25ff79888cf1470ecf75694d244719b5505b79))
* **engine-netcdf:** serve values in display units like the other gridded engines ([#1212](https://github.com/mrauhala/meteocore/issues/1212)) ([bd5a47b](https://github.com/mrauhala/meteocore/commit/bd5a47b2f9ab49b8541d27c5b69bc74dae15b262))
* **engine-querydata:** report parameter units from FMI parameter numbers ([#1216](https://github.com/mrauhala/meteocore/issues/1216)) ([dc1c0f0](https://github.com/mrauhala/meteocore/commit/dc1c0f03036fcaa105cea61118415c680f2e4873))
* **engine-zarr:** serve values in display units, and precipitation rates in mm/h ([#1217](https://github.com/mrauhala/meteocore/issues/1217)) ([00ff604](https://github.com/mrauhala/meteocore/commit/00ff604df43462eb737efc63d32376b5b69577fa))
* **units:** serve CF fractions in unit 1 as percent when the standard name says so ([#1219](https://github.com/mrauhala/meteocore/issues/1219)) ([91a8850](https://github.com/mrauhala/meteocore/commit/91a88502828a5a6d251cb6bf7a9873aa1db2c832))
* **styles:** unconfigured single-parameter layers take the built-in default ([#1218](https://github.com/mrauhala/meteocore/issues/1218)) ([0e0f235](https://github.com/mrauhala/meteocore/commit/0e0f2352a8c48d12ddde3c229362cef562f6da4a))
* **engine-querydata:** default to the short name and accept it in EDR ([#1221](https://github.com/mrauhala/meteocore/issues/1221)) ([26927a5](https://github.com/mrauhala/meteocore/commit/26927a57cc9a6b5ec3cbf54e581aa31250beb6bb))
* **workbench:** lay out the map's draw-mode and basemap choices without a grid legend ([#1227](https://github.com/mrauhala/meteocore/issues/1227)) ([5d536ea](https://github.com/mrauhala/meteocore/commit/5d536eaa6acf8ff61a43e61a0571085d32873e2f))
* **workbench:** count every loaded frame in the loading chip and skip it for short holds ([#1229](https://github.com/mrauhala/meteocore/issues/1229)) ([de46935](https://github.com/mrauhala/meteocore/commit/de469354c75f35a069180cce2412dd5df4ba3a61))
* **deps:** bump rustls-webpki and webpki roots for RUSTSEC-2026-0382/0383 ([#1240](https://github.com/mrauhala/meteocore/issues/1240)) ([da4536f](https://github.com/mrauhala/meteocore/commit/da4536f45a57e529c4062a74bde5aa9bc41a5cc0))
* **edr:** draw each cross-section PNG panel with its parameter's style ([#1241](https://github.com/mrauhala/meteocore/issues/1241)) ([46a94bf](https://github.com/mrauhala/meteocore/commit/46a94bf0549f0472afe01982b4ad18447e51daa3))
* **station-grid:** cache key after a revision, re-checks of older times, CSV and BUFR instants ([#1248](https://github.com/mrauhala/meteocore/issues/1248)) ([1e96740](https://github.com/mrauhala/meteocore/commit/1e967402c1e8a7a45f743d3a5438e22441a4db3e))
* **querydata:** read Latin-1 header strings instead of failing ([#1256](https://github.com/mrauhala/meteocore/issues/1256)) ([f9d4040](https://github.com/mrauhala/meteocore/commit/f9d4040613aff593acce0779c430f7111606e7ea))
* **reload:** rebuilt WIS2 collections take over the replaced state ([#1258](https://github.com/mrauhala/meteocore/issues/1258)) ([7939bc1](https://github.com/mrauhala/meteocore/commit/7939bc1a0fe395ed0168782ad9ccac918994d5eb))
* **deps:** bump ctutils and tokio for RUSTSEC-2026-0385 and -0386 ([#1266](https://github.com/mrauhala/meteocore/issues/1266)) ([e0205b9](https://github.com/mrauhala/meteocore/commit/e0205b96fcf49558c4ea3872e4299f7490b8486c))
* **collections:** match the FMI composite's current file name ([#1268](https://github.com/mrauhala/meteocore/issues/1268)) ([c1b9526](https://github.com/mrauhala/meteocore/commit/c1b952671660549fe3a9ec9d337350bee2b675fd))
* **units:** serve geopotential in m2 s-2 and derive geopotential height ([#1272](https://github.com/mrauhala/meteocore/issues/1272)) ([56ce784](https://github.com/mrauhala/meteocore/commit/56ce78410735fdd3b6484e85c0458d049e5afdcf))
* **api:** JSON 400 for 3D Tiles and preview queries, tile path segments and query-less routes ([#1277](https://github.com/mrauhala/meteocore/issues/1277)) ([ee72806](https://github.com/mrauhala/meteocore/commit/ee7280676c15bdd0ef43c5834e6731f2e095ed43))
* **engine-grib:** name tcw and cp, and serve accumulated rates as amounts ([#1283](https://github.com/mrauhala/meteocore/issues/1283)) ([2caf395](https://github.com/mrauhala/meteocore/commit/2caf395c363157e6508790119c07a903a8c847b4))
* **geotiff:** STAC loads drop gone assets, never download on a failed read ([#1284](https://github.com/mrauhala/meteocore/issues/1284)) ([fbda2b2](https://github.com/mrauhala/meteocore/commit/fbda2b224410fd042a1f73e37d1df3261e3d37fd))
* **odim:** finish PVOL reads the deadline cuts off and stop retrying refusals ([#1285](https://github.com/mrauhala/meteocore/issues/1285)) ([c94b014](https://github.com/mrauhala/meteocore/commit/c94b014cf85cef01bca2709f50d94d4c3895056b))
* **engine-geotiff:** read, warm and re-render a republished frame, with the other [#1055](https://github.com/mrauhala/meteocore/issues/1055) follow-ups ([#1287](https://github.com/mrauhala/meteocore/issues/1287)) ([d01a351](https://github.com/mrauhala/meteocore/commit/d01a351d573625840cdbf1cda1cf5e7252691360))
* **deps:** move to zstd 0.14.3; engine-zarr registers its own zstd codec ([#1295](https://github.com/mrauhala/meteocore/issues/1295)) ([a771b56](https://github.com/mrauhala/meteocore/commit/a771b56a8f0e7c7a653505703adaa042ae7b718c))
* **server:** size the rendered-image cache from [server] rendered_cache_mb ([#1292](https://github.com/mrauhala/meteocore/issues/1292)) ([c069972](https://github.com/mrauhala/meteocore/commit/c06997284962ecd931c61637fb9676990a579379))
* **state:** one warm-up write policy, concurrent logged shutdown flushes, NIL bulletins not failures ([#1293](https://github.com/mrauhala/meteocore/issues/1293)) ([62f09fa](https://github.com/mrauhala/meteocore/commit/62f09fa96a28ece9f90a491722130c31f037fc13))
* **engine-grib:** one-shard grid cache, so a window the field plan admits stays resident ([#1303](https://github.com/mrauhala/meteocore/issues/1303)) ([20e9336](https://github.com/mrauhala/meteocore/commit/20e9336fe006e3ec2fd7087cbd4b9f6e1876360f))
* **engine-netcdf:** keep serving old runs through a 429 storm and pace a throttling host ([#1322](https://github.com/mrauhala/meteocore/issues/1322)) ([b78b581](https://github.com/mrauhala/meteocore/commit/b78b58175039fdb48a62f86dbf8a553b5c7dc937))
* **ds-storage:** a document retry after a 429 no longer claims a 100 ms wait ([#1323](https://github.com/mrauhala/meteocore/issues/1323)) ([107801a](https://github.com/mrauhala/meteocore/commit/107801a4c39b821e0b0be8f1d36af36ded712300))
* **engine-grib:** keep EDR area edges and axes on the 0.1° grid nodes ([#1346](https://github.com/mrauhala/meteocore/issues/1346)) ([290bc34](https://github.com/mrauhala/meteocore/commit/290bc34e7e2599b63196e9b14265e231be77a2b4))
* **storage:** answer an upstream that keeps throttling with 503 and Retry-After, and retry S3 longer ([#1362](https://github.com/mrauhala/meteocore/issues/1362)) ([b73c62a](https://github.com/mrauhala/meteocore/commit/b73c62a7014edd1a482b7ebc8f1a7d54aa030b55))


### Performance Improvements

* **engine-odim:** download PVOL volumes concurrently in EDR datetime walks ([#1128](https://github.com/mrauhala/meteocore/issues/1128)) ([27523ac](https://github.com/mrauhala/meteocore/commit/27523ace03c8089fe9871ba555a2fc83b904220e))
* **api-features:** simplify the items page map geometry and render the page once ([#1158](https://github.com/mrauhala/meteocore/issues/1158)) ([e45ece7](https://github.com/mrauhala/meteocore/commit/e45ece76da1504313d3ca6d1eafce296c3618a8a))
* **engine-geotiff:** skip tiles the footprint misses and refine the map grid within it ([#1185](https://github.com/mrauhala/meteocore/issues/1185)) ([c79d57b](https://github.com/mrauhala/meteocore/commit/c79d57bf684dc5c9c7115e3b8195ac03155f5d24))
* **engine-odim:** warm the newest cell sets, build cold CELLS windows in parallel, release render slots while waiting ([#1198](https://github.com/mrauhala/meteocore/issues/1198)) ([fea0ae6](https://github.com/mrauhala/meteocore/commit/fea0ae6e56b7bafcfb6f80ae6c885d32677dc456))
* **engine-odim:** concurrent PVOL reads share in-flight volume downloads ([#1201](https://github.com/mrauhala/meteocore/issues/1201)) ([428c420](https://github.com/mrauhala/meteocore/commit/428c42072d61e86804fecedde9383bdc24552644))
* **engine-csv:** serve temporal and spatial extents from load snapshot ([#1255](https://github.com/mrauhala/meteocore/issues/1255)) ([f480f99](https://github.com/mrauhala/meteocore/commit/f480f992b517ee423fbcc929a1a4797bbf142059))
* **engine-geotiff:** read new COG headers concurrently, newest first ([#1257](https://github.com/mrauhala/meteocore/issues/1257)) ([be49abb](https://github.com/mrauhala/meteocore/commit/be49abb63c29c74e884a21c1829257c4a14f86b1))
* **engine-odim:** read only a moment's byte ranges on a cold PVOL miss ([#1260](https://github.com/mrauhala/meteocore/issues/1260)) ([fbccf39](https://github.com/mrauhala/meteocore/commit/fbccf391c37214e0c7019d0e5763a41536a17a83))
* **engine-odim:** admit PVOL EDR volume reads through a memory budget ([#1270](https://github.com/mrauhala/meteocore/issues/1270)) ([e22bd6f](https://github.com/mrauhala/meteocore/commit/e22bd6f4eaa745946aef3e0cd52f3ec9c2794a64))
* **engine-netcdf:** read only the window an EDR query samples through OPeNDAP ([#1271](https://github.com/mrauhala/meteocore/issues/1271)) ([f6b2c3f](https://github.com/mrauhala/meteocore/commit/f6b2c3f03f0813fd7efb03e8c3ad1c16226dd052))
* **engine-odim:** ranged read-ahead for PVOL walks, no whole-file copy on decode ([#1278](https://github.com/mrauhala/meteocore/issues/1278)) ([930e5b5](https://github.com/mrauhala/meteocore/commit/930e5b542d0953f2ccd3df969cffe83c1cdff2c5))
* **netcdf:** one OPeNDAP request per step for an EDR query's variables ([#1282](https://github.com/mrauhala/meteocore/issues/1282)) ([6aedaee](https://github.com/mrauhala/meteocore/commit/6aedaeef0e21fad9d7badd35d7efb97083fbe75a))
* **engine-csv:** match areas on the station inventory and serve the Features bbox ([#1291](https://github.com/mrauhala/meteocore/issues/1291)) ([ab80e97](https://github.com/mrauhala/meteocore/commit/ab80e979ee143ec915a491de3c9e02286744416a))
* **engine-grib:** up to 16 fields in flight, and long EDR windows read around the grid cache ([#1298](https://github.com/mrauhala/meteocore/issues/1298)) ([e01b313](https://github.com/mrauhala/meteocore/commit/e01b31312bef6d31b787554e47b2f31b23d81d82))
* **engine-grib:** position queries decode only the CCSDS blocks their points need ([#1304](https://github.com/mrauhala/meteocore/issues/1304)) ([8eb3849](https://github.com/mrauhala/meteocore/commit/8eb3849d5f27e28cfd56304078deac64bd2b29ef))
* **engine-grib:** uncached CCSDS point reads fetch a prefix or only the indexed blocks ([#1317](https://github.com/mrauhala/meteocore/issues/1317)) ([6040bb2](https://github.com/mrauhala/meteocore/commit/6040bb27d734799d5fb2d2c62c39e705ad50c215))
* **server:** turn on jemalloc background purging at startup ([#1319](https://github.com/mrauhala/meteocore/issues/1319)) ([ca09c9a](https://github.com/mrauhala/meteocore/commit/ca09c9a9baed7a40a350d6caef2da298b2fb0280))
* **engine-odim:** HDF5 decodes keep no second copy in hdf5-reader's caches ([#1320](https://github.com/mrauhala/meteocore/issues/1320)) ([819c050](https://github.com/mrauhala/meteocore/commit/819c05050ac11c581f6fd92cfe5b828872e95985))
* **engine-geotiff:** an unread collection pre-warms and keeps only its newest COG frame ([#1321](https://github.com/mrauhala/meteocore/issues/1321)) ([59261c2](https://github.com/mrauhala/meteocore/commit/59261c2072f45eed8d6e5e3b68ed2387df26189c))
* **engine-grib:** point reads of GFS complex packing from row checkpoints ([#1326](https://github.com/mrauhala/meteocore/issues/1326)) ([a046c31](https://github.com/mrauhala/meteocore/commit/a046c31f11a37a81017b02e72b89106fcb011bc6))
* **engine-grib:** sample CRS:84 and Web Mercator map tiles separably ([#1343](https://github.com/mrauhala/meteocore/issues/1343)) ([3ce9667](https://github.com/mrauhala/meteocore/commit/3ce96678b24df3efee64fec077cfd87b62e81655))
* **engine-grib:** derive the point-index cache size from the message cache ([#1344](https://github.com/mrauhala/meteocore/issues/1344)) ([b7a90d9](https://github.com/mrauhala/meteocore/commit/b7a90d9ef6afe022c134f7b4b7d5826001a6e2fe))
* **engine-grib:** keep new grids and position windows resident in a full cache ([#1345](https://github.com/mrauhala/meteocore/issues/1345)) ([14437ae](https://github.com/mrauhala/meteocore/commit/14437aea0d077da96a046191c45604914ba55fd5))
* **engine-grib:** key map caches on the message drawn, not on the whole catalog ([#1348](https://github.com/mrauhala/meteocore/issues/1348)) ([b48e949](https://github.com/mrauhala/meteocore/commit/b48e949aeb22b2de603d7148babe09df2d5b2ffc))
* **api-edr:** write CoverageJSON values at the source's precision ([#1349](https://github.com/mrauhala/meteocore/issues/1349)) ([8d79ba7](https://github.com/mrauhala/meteocore/commit/8d79ba7cf5ac94792e0d90443070c1760a1a37d8))
* **engine-grib:** pre-warm a new run's messages that position queries read ([#1350](https://github.com/mrauhala/meteocore/issues/1350)) ([e605077](https://github.com/mrauhala/meteocore/commit/e605077892b87efce9167156accf303604c51f04))
* **engine-grib:** build a cold point index only as far as the query's points ([#1352](https://github.com/mrauhala/meteocore/issues/1352)) ([8fa1c2a](https://github.com/mrauhala/meteocore/commit/8fa1c2add956d0a0e0aa70c16f0ad6e7e0efac15))
* **engine-zarr:** count Icechunk storage I/O and load manifests and shard indexes at catalog build ([#1357](https://github.com/mrauhala/meteocore/issues/1357)) ([5400564](https://github.com/mrauhala/meteocore/commit/540056431faafc4269eb9e4c249a4f5aca8536f3))

## [0.12.0](https://github.com/mrauhala/meteocore/compare/v0.11.0...v0.12.0) (2026-10-17)


### ⚠ Breaking Changes

* **edr:** list /instances newest first ([#1054](https://github.com/mrauhala/meteocore/issues/1054)) ([4473443](https://github.com/mrauhala/meteocore/commit/4473443bf27bb40ce931355b8e0290573f52e8f5))


### Features

* **server:** log user agent and referer in the request log ([#1069](https://github.com/mrauhala/meteocore/issues/1069)) ([7d2887e](https://github.com/mrauhala/meteocore/commit/7d2887e197a62c462bb960b4c75633314f268ea0))
* **edr:** offer CSV output for station series ([#1085](https://github.com/mrauhala/meteocore/issues/1085)) ([40d43cb](https://github.com/mrauhala/meteocore/commit/40d43cb86e604b193cba334e7bbd7ffffc051a3d))
* license MeteoCore and ship third-party notices ([#1086](https://github.com/mrauhala/meteocore/issues/1086)) ([e3953b5](https://github.com/mrauhala/meteocore/commit/e3953b5874499003b61c47e8a3f71b24dec4b554))
* **engine-postgis:** set-based area path, value budget instead of a station ceiling ([#1098](https://github.com/mrauhala/meteocore/issues/1098)) ([6b84996](https://github.com/mrauhala/meteocore/commit/6b84996e87fc3b8618e34984f1bd78ddc9c65d74))
* **api-wms:** GetFeatureInfo answers the EDR position value at the clicked pixel ([#1099](https://github.com/mrauhala/meteocore/issues/1099)) ([3a5b1f0](https://github.com/mrauhala/meteocore/commit/3a5b1f0ee64e4cb7077e0560faeaeef93a38bd8b))
* **core:** ds_core::cf groundwork for CF-NetCDF grids ([#1104](https://github.com/mrauhala/meteocore/issues/1104)) ([7c0153d](https://github.com/mrauhala/meteocore/commit/7c0153dabc6a8be0aeb22401c7297e0400497d22))
* **core:** shared f32 map sampler over a regular source grid ([#1105](https://github.com/mrauhala/meteocore/issues/1105)) ([360ed9c](https://github.com/mrauhala/meteocore/commit/360ed9c0b646381d030d6ced6a71e1f5a595156a))
* **storage:** template discovery with runs and leads, conditional range reads ([#1107](https://github.com/mrauhala/meteocore/issues/1107)) ([2126118](https://github.com/mrauhala/meteocore/commit/21261189fb98b9d73bcb36be448ae7d299d0dd41))
* **engine-netcdf:** CF-NetCDF engine for local files, with runs, for WMS, Maps and Tiles ([#1109](https://github.com/mrauhala/meteocore/issues/1109)) ([bcff869](https://github.com/mrauhala/meteocore/commit/bcff869c5b5bb5392b157d1b04c6f308f0d9a79a))
* **engine-netcdf:** remote files read in place by HTTP range, with caches, for MEPS on thredds.met.no ([#1117](https://github.com/mrauhala/meteocore/issues/1117)) ([04dc3fe](https://github.com/mrauhala/meteocore/commit/04dc3fe7bdbe98944c2bd43be9a1660013ab5c52))


### Bug Fixes

* **engine-bufr:** default the WIS2 warm-up to the shorter of retention and a day ([#1053](https://github.com/mrauhala/meteocore/issues/1053)) ([5cef7de](https://github.com/mrauhala/meteocore/commit/5cef7de55a22d751ff0ec23158cc08ab0f1ed027))
* **deps:** bump quinn-proto and rustls for new RustSec advisories ([#1070](https://github.com/mrauhala/meteocore/issues/1070)) ([9225635](https://github.com/mrauhala/meteocore/commit/9225635eb07e88476f9f876027378aa1af06025b))
* **api-maps:** reject unknown query parameters on the map routes ([#1078](https://github.com/mrauhala/meteocore/issues/1078)) ([1ba74d2](https://github.com/mrauhala/meteocore/commit/1ba74d2452408284a31539ca5772978be6be048d))
* **cap:** over the per-render area cap, leave out the least severe warnings ([#1068](https://github.com/mrauhala/meteocore/issues/1068)) ([7523814](https://github.com/mrauhala/meteocore/commit/75238145294aae9346a985aba13cc7917b414866))
* **engine-postgis:** keep configured station properties filterable with no stations loaded ([#1071](https://github.com/mrauhala/meteocore/issues/1071)) ([c26fc19](https://github.com/mrauhala/meteocore/commit/c26fc1962cc5aef18de54a842cb165ed3919ecdb))
* **engine-geotiff:** fail the read when a remote COG tile fetch keeps failing ([#1076](https://github.com/mrauhala/meteocore/issues/1076)) ([37c0efe](https://github.com/mrauhala/meteocore/commit/37c0efed35b5e5226d60b48b2d3c3f64c40c657e))
* **render:** make rendered, cell-set and strike-window cache weights count their allocation ([#1079](https://github.com/mrauhala/meteocore/issues/1079)) ([63061ba](https://github.com/mrauhala/meteocore/commit/63061ba5048b4cde3c66a8bf51ba267840b780bc))
* **engine-geotiff:** bound the EDR polygon mask and cold STAC metadata loads ([#1077](https://github.com/mrauhala/meteocore/issues/1077)) ([e165017](https://github.com/mrauhala/meteocore/commit/e165017fa8ddbfda8ff3426cc65e79932973b30f))
* **engine-grib:** advertise parameters from every retained run ([#1080](https://github.com/mrauhala/meteocore/issues/1080)) ([f742ec1](https://github.com/mrauhala/meteocore/commit/f742ec143a5f16194a88ce4968de6027f6544b62))
* **engine-postgis:** report station lists cut at a configurable max_locations ([#1084](https://github.com/mrauhala/meteocore/issues/1084)) ([3263f11](https://github.com/mrauhala/meteocore/commit/3263f11816984fdded00e61688814292184edba5))
* **api-wms:** case-insensitive parameter names, schema-valid capabilities, text/xml exceptions ([#1088](https://github.com/mrauhala/meteocore/issues/1088)) ([21a96d7](https://github.com/mrauhala/meteocore/commit/21a96d76e745c4734ad905ec316c38e690a86d59))
* **api-wms:** Table E.1 exception codes and no content past the poles ([#1090](https://github.com/mrauhala/meteocore/issues/1090)) ([e3b48f1](https://github.com/mrauhala/meteocore/commit/e3b48f16552c042ee1ba29bb32d07c1e7dbfbb74))
* **render:** encode empty and error images in the requested format ([#1092](https://github.com/mrauhala/meteocore/issues/1092)) ([450cee4](https://github.com/mrauhala/meteocore/commit/450cee4ab69facfd81150174d1303654c2f251a8))
* **api-wms:** empty image for a projected BBOX wholly outside its CRS ([#1096](https://github.com/mrauhala/meteocore/issues/1096)) ([ddf9f6b](https://github.com/mrauhala/meteocore/commit/ddf9f6b1c6922e604c3e5ad95912686094a14173))
* **engine-postgis:** serve configured parameter descriptions before the first refresh ([#1111](https://github.com/mrauhala/meteocore/issues/1111)) ([d821ba7](https://github.com/mrauhala/meteocore/commit/d821ba7e9243d99d2bef105f51f8fffed2eb15c6))
* **api-wms:** list capabilities layers in collection-id order, so the WMS ETS tests the same layers every run ([#1118](https://github.com/mrauhala/meteocore/issues/1118)) ([f715883](https://github.com/mrauhala/meteocore/commit/f715883936636b354e92173c07e88f79f86eecb9))
* **engine-geotiff:** a remote COG gone after the scan draws nodata and leaves the catalog instead of a 503 loop ([#1120](https://github.com/mrauhala/meteocore/issues/1120)) ([7e13007](https://github.com/mrauhala/meteocore/commit/7e13007fc7acd6e73aa8252dc2bdd327987d5e54))
* **api-maps:** reject unknown legend parameters, JSON 400 for duplicate parameters ([#1122](https://github.com/mrauhala/meteocore/issues/1122)) ([b958d47](https://github.com/mrauhala/meteocore/commit/b958d47a631076331d58a2b151b8c65c69a73e19))


### Performance Improvements

* **api-wms:** memoize the error tile and encode empty and error images in the render job ([#1094](https://github.com/mrauhala/meteocore/issues/1094)) ([c934fe7](https://github.com/mrauhala/meteocore/commit/c934fe779386f7493572289306cfb491f348af46))
* **edr:** share the location snapshot instead of copying it per request ([#1095](https://github.com/mrauhala/meteocore/issues/1095)) ([a1b252f](https://github.com/mrauhala/meteocore/commit/a1b252f88d24b91b30a6214c4784b1df268ca4f9))
* **engine-geotiff:** check STAC EDR budgets before cold loads and long listings ([#1116](https://github.com/mrauhala/meteocore/issues/1116)) ([8a78922](https://github.com/mrauhala/meteocore/commit/8a78922e623553500553c8328f5d438b11f73021))
* **executor:** one query runtime for EDR and GetFeatureInfo, which gets its own deadline ([#1115](https://github.com/mrauhala/meteocore/issues/1115)) ([4736f64](https://github.com/mrauhala/meteocore/commit/4736f645d13a9b3355f338f8fad1590a261dfa92))
* **core:** refine SourceGrid's projection grid only over the footprint it samples ([#1112](https://github.com/mrauhala/meteocore/issues/1112)) ([27fe584](https://github.com/mrauhala/meteocore/commit/27fe5846f091368d266966fb76ceddefda75a20f))

## [0.11.0](https://github.com/mrauhala/meteocore/compare/v0.10.0...v0.11.0) (2026-10-11)


### Features

* **edr:** repeating datetime interval Rn/date-time/duration ([#957](https://github.com/mrauhala/meteocore/issues/957)) ([c3970f4](https://github.com/mrauhala/meteocore/commit/c3970f43bcc91ccebc08f17edc05df76f237c8c2))
* **wind:** derive wind speed and direction from u/v components ([#960](https://github.com/mrauhala/meteocore/issues/960)) ([1b9b2cc](https://github.com/mrauhala/meteocore/commit/1b9b2cc9c45d2c961296b06fb89c0b2826804a57))
* **edr:** HTML for every data query, the location list and items ([#978](https://github.com/mrauhala/meteocore/issues/978)) ([83ad8a8](https://github.com/mrauhala/meteocore/commit/83ad8a89e8f3efe2992be9bbd8ba94d75ae08e71))
* **edr:** HTML pages hold all their JSON information and link members ([#987](https://github.com/mrauhala/meteocore/issues/987)) ([1d4aa0d](https://github.com/mrauhala/meteocore/commit/1d4aa0dcab3cc264809ad1cf6f39cf085450d5ab))
* **edr:** declare the EDR 1.2 conformance classes ([#981](https://github.com/mrauhala/meteocore/issues/981)) ([9800188](https://github.com/mrauhala/meteocore/commit/98001888363b1e97fafd21a1824021f69b4dfb32))
* **engine-cap:** persist the WIS2 alert set across restarts ([#1031](https://github.com/mrauhala/meteocore/issues/1031)) ([733ba56](https://github.com/mrauhala/meteocore/commit/733ba5624a8cb2ef666949139ddd0b3afec5b254))
* **engine-bufr:** persist the WIS2 report store across restarts ([#1035](https://github.com/mrauhala/meteocore/issues/1035)) ([70fc760](https://github.com/mrauhala/meteocore/commit/70fc760672eb073293ffe11fe66083efb1e28c59))
* **server:** serve /robots.txt that stops crawlers at collection pages ([#1037](https://github.com/mrauhala/meteocore/issues/1037)) ([edf9182](https://github.com/mrauhala/meteocore/commit/edf918255392ddeffba0fd53500ad8ddfdbfa6db))


### Bug Fixes

* **edr:** filter /locations by bbox and datetime before paging ([#959](https://github.com/mrauhala/meteocore/issues/959)) ([2b4f3a2](https://github.com/mrauhala/meteocore/commit/2b4f3a295d2c3ce5ce67f04653f1819bc4854e25))
* **edr:** z returns only intersecting levels and caps z lists ([#973](https://github.com/mrauhala/meteocore/issues/973)) ([b885913](https://github.com/mrauhala/meteocore/commit/b88591312ab40675f038308f4ac633ce537a6eac))
* **edr:** complete /edr/api status codes, gate locations, crs on every data query ([#975](https://github.com/mrauhala/meteocore/issues/975)) ([d45f8fd](https://github.com/mrauhala/meteocore/commit/d45f8fd5bb895b9f829e3cce8ce46646fb89b7ca))
* **edr:** serve items as EDR GeoJSON and percent-encode location links ([#976](https://github.com/mrauhala/meteocore/issues/976)) ([a5dff53](https://github.com/mrauhala/meteocore/commit/a5dff5311d6c5a171b4b9540059dc88cb92f5011))
* **edr:** GRIB and Satellite datetime selects only intersecting steps ([#974](https://github.com/mrauhala/meteocore/issues/974)) ([7974784](https://github.com/mrauhala/meteocore/commit/7974784a2a94df00845115c8117bbecbbab55155))
* **edr:** collection links to query end points, typed license link, observedProperty id ([#980](https://github.com/mrauhala/meteocore/issues/980)) ([25a12b0](https://github.com/mrauhala/meteocore/commit/25a12b03c2c5f92096514d9bb69b8472f9dbac48))
* **edr:** keep every datetime-list instant on grids, no-step engines and CSV areas ([#972](https://github.com/mrauhala/meteocore/issues/972)) ([1cbd164](https://github.com/mrauhala/meteocore/commit/1cbd1646b2bab0eae0d62d280fae0337af904968))
* **edr:** return only cells that meet the area, every parameter by default ([#977](https://github.com/mrauhala/meteocore/issues/977)) ([b0ad41f](https://github.com/mrauhala/meteocore/commit/b0ad41f554bcacaf567262a638d33c79b1db15ee))
* **edr:** UCUM unit type, instances list links and instance titles ([#985](https://github.com/mrauhala/meteocore/issues/985)) ([d90179d](https://github.com/mrauhala/meteocore/commit/d90179d1a9da142195000acc4879e3169990f19e))
* **edr:** accept limit on trajectory and cube, PVOL cross-section z selects sweeps ([#986](https://github.com/mrauhala/meteocore/issues/986)) ([b24e357](https://github.com/mrauhala/meteocore/commit/b24e3571211e1e10769c1045cec1b7e86e08b85c))
* **edr:** ignore limit for PNG and HTML, name stations on data-query HTML pages ([#989](https://github.com/mrauhala/meteocore/issues/989)) ([839469d](https://github.com/mrauhala/meteocore/commit/839469dd27f32d49e7103a8e8210ca01ae2b23da))
* **metrics:** collection health gauges follow live status ([#991](https://github.com/mrauhala/meteocore/issues/991)) ([3508923](https://github.com/mrauhala/meteocore/commit/3508923d561537299d671098f139ab1c0ae88ebe))
* **odim:** a deadline or storage failure fails the PVOL read instead of blanking it ([#996](https://github.com/mrauhala/meteocore/issues/996)) ([3d1cfa5](https://github.com/mrauhala/meteocore/commit/3d1cfa527c11473eb1acf194fee1bd434b90738e))
* **engine-cap:** keep standard CAP properties filterable with no alerts loaded ([#1013](https://github.com/mrauhala/meteocore/issues/1013)) ([ec7f9ee](https://github.com/mrauhala/meteocore/commit/ec7f9ee18c212464c7bee51a8ef9e5cf7f75b27d))
* **health:** data_age_secs is the age of the newest data, not of the last poll ([#1017](https://github.com/mrauhala/meteocore/issues/1017)) ([9aee370](https://github.com/mrauhala/meteocore/commit/9aee370b289fcceefc44cf61defd8ed5e722bb08))
* **bufr:** decode the WIS2 SYNOP messages that still failed ([#1021](https://github.com/mrauhala/meteocore/issues/1021)) ([67a4434](https://github.com/mrauhala/meteocore/commit/67a44343a95e1960e540ced936f3d77ca2e34de6))
* **api-wms:** advertise MaxWidth, MaxHeight and LayerLimit in GetCapabilities ([#1014](https://github.com/mrauhala/meteocore/issues/1014)) ([82ef4cc](https://github.com/mrauhala/meteocore/commit/82ef4cc8e0b9276139e402bfa7597c1a8377a9b4))
* **discovery:** never load a publisher's in-progress dotfiles or temp files ([#1015](https://github.com/mrauhala/meteocore/issues/1015)) ([dc5c16f](https://github.com/mrauhala/meteocore/commit/dc5c16f70eb5c2355736963fe8c6d81c628ed8f3))
* **engine-grib:** give hour-window aggregates their own time axes ([#1019](https://github.com/mrauhala/meteocore/issues/1019)) ([f377fa4](https://github.com/mrauhala/meteocore/commit/f377fa43c20d696c54a99510c54216f4ab063f83))
* **engine-geotiff:** retry a failed remote COG header read next poll, not by full download ([#1020](https://github.com/mrauhala/meteocore/issues/1020)) ([d667dad](https://github.com/mrauhala/meteocore/commit/d667dadf29c36763dfcbfc30a043841f546dc04c))
* **storage:** give background whole-object fetches room for object_store's retry ([#1034](https://github.com/mrauhala/meteocore/issues/1034)) ([27b2f52](https://github.com/mrauhala/meteocore/commit/27b2f52b6123fe99c1a754233a4d53b89a9eef85))


### Performance Improvements

* **odim:** keep pre-warmed PVOL sweeps in the pixel cache ([#997](https://github.com/mrauhala/meteocore/issues/997)) ([eacafae](https://github.com/mrauhala/meteocore/commit/eacafaefca48db5a56823c24c533949e0ca3657c))
* **odim:** a cold PVOL pixel miss decodes only the requested moment ([#998](https://github.com/mrauhala/meteocore/issues/998)) ([0a34c82](https://github.com/mrauhala/meteocore/commit/0a34c82e763b440ba25abf739a000aa61d699508))
* **wms:** default the rendered-image cache to 256 MB ([#1016](https://github.com/mrauhala/meteocore/issues/1016)) ([fe2cdca](https://github.com/mrauhala/meteocore/commit/fe2cdcae6e9b0825b6f4e75e087ea29f06a1cbf8))
* **engine-geotiff:** pre-warm new remote COG frames for their first view ([#1018](https://github.com/mrauhala/meteocore/issues/1018)) ([e79939c](https://github.com/mrauhala/meteocore/commit/e79939c0a89817a87157c3bc0521ef6e29e3d09a))
* **edr,wms:** describe long run axes as ranges and page /instances ([#1032](https://github.com/mrauhala/meteocore/issues/1032)) ([1f5d350](https://github.com/mrauhala/meteocore/commit/1f5d350e29c2ee36b0a9fa339afc93f11c3a4645))

## [0.10.0](https://github.com/mrauhala/meteocore/compare/v0.9.0...v0.10.0) (2026-10-01)


### Features

* **wis2:** ds-wis2 consumer client crate + Wis2Config ([#690](https://github.com/mrauhala/meteocore/issues/690)) ([fd24158](https://github.com/mrauhala/meteocore/commit/fd241588f390b27b101fd56a31ffed3c94ebd275))
* **cap:** WIS2 push source — [cap.wis2] subscription, supersede/cancel, MeteoAlarm zone geometry ([#691](https://github.com/mrauhala/meteocore/issues/691)) ([7ebeb4d](https://github.com/mrauhala/meteocore/commit/7ebeb4d0769da6768e836c6121105f9728c20698))
* **bufr:** engine-bufr — WMO BUFR surface observations as EDR + Features ([#692](https://github.com/mrauhala/meteocore/issues/692)) ([3bb4e73](https://github.com/mrauhala/meteocore/commit/3bb4e739674032720b273635fa36bd5858097519))
* **bufr:** [bufr.wis2] — SYNOP observations pushed over WIS2 ([#698](https://github.com/mrauhala/meteocore/issues/698)) ([2b9fad1](https://github.com/mrauhala/meteocore/commit/2b9fad1c455582a745f8da40fc3e9d895a178734))
* **cap:** expose <parameter> and <eventCode> pairs as feature properties ([#699](https://github.com/mrauhala/meteocore/issues/699)) ([d02dc8d](https://github.com/mrauhala/meteocore/commit/d02dc8ddda24873df22cecd6e262f1e7c770c804))
* **bufr:** serve display units — K → °C, Pa → hPa, kg m-2 → mm ([#703](https://github.com/mrauhala/meteocore/issues/703)) ([c8f7427](https://github.com/mrauhala/meteocore/commit/c8f74278da4f9acdb1b8d9c39038f92f143ec499))
* **features:** filter items by feature properties ([#710](https://github.com/mrauhala/meteocore/issues/710)) ([48a8ea8](https://github.com/mrauhala/meteocore/commit/48a8ea8ef57af57864cf8ad320eb75adaecc11ca))
* **features:** add HTML representations for feature resources ([#711](https://github.com/mrauhala/meteocore/issues/711)) ([6c4fa2f](https://github.com/mrauhala/meteocore/commit/6c4fa2f3c83a9f4826ed35e8fd6945f2786ea562))
* **grib:** split sources into vertical collections ([#750](https://github.com/mrauhala/meteocore/issues/750)) ([95b5ba6](https://github.com/mrauhala/meteocore/commit/95b5ba639681c8de706bf66bb940c8707dfd8a53))
* **ogc:** shared OGC API root with Maps and Tiles building blocks, phase 1 of [#789](https://github.com/mrauhala/meteocore/issues/789) ([#791](https://github.com/mrauhala/meteocore/issues/791)) ([c784dfd](https://github.com/mrauhala/meteocore/commit/c784dfdd0b41d6856a756ed996dd800c3750fad4))
* **ogc:** Features at the shared OGC API root, phase 2 of [#789](https://github.com/mrauhala/meteocore/issues/789) ([#803](https://github.com/mrauhala/meteocore/issues/803)) ([37186e7](https://github.com/mrauhala/meteocore/commit/37186e7c807f8a567af816101838d7e8d21d5e97))
* **html:** API chips and a Maps / map tiles / vector tiles switch on collection pages ([#813](https://github.com/mrauhala/meteocore/issues/813)) ([3127011](https://github.com/mrauhala/meteocore/commit/31270112f7f4caaed6614d3851baa0e7efc5e60b))
* **landing:** stop advertising the per-API Maps, Tiles and Features services ([#815](https://github.com/mrauhala/meteocore/issues/815)) ([2bfd85f](https://github.com/mrauhala/meteocore/commit/2bfd85f0b5d2d96b8438301995f08c9cc0442a87))
* **geo:** geostationary projection and CF grid-mapping parser ([#820](https://github.com/mrauhala/meteocore/issues/820)) ([ecffaa3](https://github.com/mrauhala/meteocore/commit/ecffaa32b0b7034a4441a0e8b8a45968e5ec1999))
* **resample:** refine ProjectionGrid cells on a domain boundary ([#821](https://github.com/mrauhala/meteocore/issues/821)) ([b432d93](https://github.com/mrauhala/meteocore/commit/b432d933ce6abe4d3758cdd5a2b5c8fb0c5f0872))
* **map:** per-parameter time axes in WMS, Maps and Tiles ([#822](https://github.com/mrauhala/meteocore/issues/822)) ([99933ae](https://github.com/mrauhala/meteocore/commit/99933aef0ab06da69b35cd162a8903458bd4f2e4))
* **satellite:** engine-satellite, GOES-R ABI imagery over WMS, Maps and Tiles ([#824](https://github.com/mrauhala/meteocore/issues/824)) ([68a3a94](https://github.com/mrauhala/meteocore/commit/68a3a94a57ac56ea19256c00918db6b01c866955))
* **satellite:** EDR position, area and radius; per-parameter EDR extents ([#825](https://github.com/mrauhala/meteocore/issues/825)) ([15eb72a](https://github.com/mrauhala/meteocore/commit/15eb72a416c4262d5ff3906da976e68c977dea16))
* **preview:** per-parameter time axes in the time slider ([#827](https://github.com/mrauhala/meteocore/issues/827)) ([4b1bfed](https://github.com/mrauhala/meteocore/commit/4b1bfed7d7d278f51d5b730ed7c8f682bb85ff59))
* **satellite:** GOES-18 across the antimeridian ([#829](https://github.com/mrauhala/meteocore/issues/829)) ([53a023c](https://github.com/mrauhala/meteocore/commit/53a023c07a0aef5d62e5c69f7ebc47d370c24155))
* **satellite:** Himawari-9 from ISatSS tiles ([#831](https://github.com/mrauhala/meteocore/issues/831)) ([885d6cc](https://github.com/mrauhala/meteocore/commit/885d6ccf27474fa4a55c8f149f8ed6b87e0bcdb7))
* **edr:** accept media types in the f parameter ([#834](https://github.com/mrauhala/meteocore/issues/834)) ([ceb2da6](https://github.com/mrauhala/meteocore/commit/ceb2da6d7f5c1bf341eac1e76ef3734c442b3fb4))
* **server:** make render concurrency configurable with [server] render_concurrency ([#859](https://github.com/mrauhala/meteocore/issues/859)) ([931736b](https://github.com/mrauhala/meteocore/commit/931736b7a10c614229c53837a41eef1e80b3cad0))
* **maps,tiles:** advertise render parameters and document parameter-name ([#865](https://github.com/mrauhala/meteocore/issues/865)) ([0825419](https://github.com/mrauhala/meteocore/commit/0825419101e642561fe4500909fff1f0b6606c24))
* **nowcast:** serve signed significance contributions and one null rule per join group ([#866](https://github.com/mrauhala/meteocore/issues/866)) ([d8e78d7](https://github.com/mrauhala/meteocore/commit/d8e78d77989a1be4992f3e1b355f8f0bccb96092))
* **metrics:** render latency per collection and cache outcome ([#867](https://github.com/mrauhala/meteocore/issues/867)) ([e0d625b](https://github.com/mrauhala/meteocore/commit/e0d625b4bae6284fcbf82603a9348a6ce253b347))
* **edr,features:** log the error reason of EDR and Features failures ([#868](https://github.com/mrauhala/meteocore/issues/868)) ([df02d63](https://github.com/mrauhala/meteocore/commit/df02d63077e0260f56347706975e677e00e44128))
* **features:** CRS by reference, crs and bbox-crs on items ([#870](https://github.com/mrauhala/meteocore/issues/870)) ([ddddc59](https://github.com/mrauhala/meteocore/commit/ddddc59bf02a94b6dbcd01b94d5427c43906b397))
* **metrics:** render phase histogram and staged render rejections ([#876](https://github.com/mrauhala/meteocore/issues/876)) ([aa421ca](https://github.com/mrauhala/meteocore/commit/aa421ca8f738885d000f6c54bab80d152d87155a))
* **api-wms:** honour TRANSPARENT and BGCOLOR in GetMap ([#893](https://github.com/mrauhala/meteocore/issues/893)) ([2ce3d7e](https://github.com/mrauhala/meteocore/commit/2ce3d7e9c3c64f23f0e71dea4dfc48f0b6dfa204))
* **api-edr:** QUDT units, CF observed properties and distinct label/description in parameter metadata ([#895](https://github.com/mrauhala/meteocore/issues/895)) ([05543a6](https://github.com/mrauhala/meteocore/commit/05543a687f45258f26a411de8f46b5b49d80f8fb))
* **render:** let a named style list several parameter layers ([#900](https://github.com/mrauhala/meteocore/issues/900)) ([bdc597a](https://github.com/mrauhala/meteocore/commit/bdc597a05ddf4eb107969a795c14f8b98b5c2ff6))
* **render:** widen the default temperature palette to one scale for every level ([#901](https://github.com/mrauhala/meteocore/issues/901)) ([cec31f8](https://github.com/mrauhala/meteocore/commit/cec31f8feb1c407cc93ab01b2de6622437c09c93))
* **render:** RGB composite primitive with per-channel range, gamma and band differences ([#904](https://github.com/mrauhala/meteocore/issues/904)) ([0a398e4](https://github.com/mrauhala/meteocore/commit/0a398e45fc03c3a349c065bada83297df02a4da2))
* **satellite:** multi-band raster request that shares one coordinate map ([#905](https://github.com/mrauhala/meteocore/issues/905)) ([52923ec](https://github.com/mrauhala/meteocore/commit/52923ecc8d9218d2adb3f4dbc71f632103da9484))
* **satellite:** RGB composite definitions with their own time axis ([#909](https://github.com/mrauhala/meteocore/issues/909)) ([3393946](https://github.com/mrauhala/meteocore/commit/33939465a8ce5de7df499b0276dba76df02852a8))
* **maps:** serve RGB composites as their own WMS, Maps and Tiles layers ([#911](https://github.com/mrauhala/meteocore/issues/911)) ([8f8d9f3](https://github.com/mrauhala/meteocore/commit/8f8d9f355c63cf566ca805dde828ee927a4c086e))
* **satellite:** GMGSI hourly global IR mosaic as a display layer ([#906](https://github.com/mrauhala/meteocore/issues/906)) ([eadde6b](https://github.com/mrauhala/meteocore/commit/eadde6b2b09e326b1381e536381f43a0c583dfc3))
* **satellite:** built-in Airmass and Night Microphysics composite recipes ([#913](https://github.com/mrauhala/meteocore/issues/913)) ([4016bd8](https://github.com/mrauhala/meteocore/commit/4016bd875425c5eff631763ad505bbd7d61e8ec9))
* **render:** lossy WebP with a QUALITY parameter and a per-collection default ([#915](https://github.com/mrauhala/meteocore/issues/915)) ([bed60b7](https://github.com/mrauhala/meteocore/commit/bed60b7f7b621e14c1f5b8eb6b2f25951ecb18d7))
* **edr:** serve CoverageJSON as application/vnd.cov+json, the EDR 1.2 media type ([#931](https://github.com/mrauhala/meteocore/issues/931)) ([f58dc40](https://github.com/mrauhala/meteocore/commit/f58dc40e1f52b72032c9a4487c217c011eba74d8))
* **edr:** items query over the collection's FeatureEngine ([#939](https://github.com/mrauhala/meteocore/issues/939)) ([a172d24](https://github.com/mrauhala/meteocore/commit/a172d2425397dd988dca606d63a6530a8f6bdb50))
* **edr:** limit on data queries and paging for /locations (EDR 1.2) ([#934](https://github.com/mrauhala/meteocore/issues/934)) ([a6b283a](https://github.com/mrauhala/meteocore/commit/a6b283accb8b80a712c870eb3deec4419f8b0cee))
* **edr:** EDR 1.2 z and datetime grammar — ignore z without a vertical axis, open and recurring z intervals, datetime lists ([#936](https://github.com/mrauhala/meteocore/issues/936)) ([bb76f3a](https://github.com/mrauhala/meteocore/commit/bb76f3a64e0c86253731caf12fd2ffe6b051d854))
* **edr:** several location ids in one locations query (EDR 1.2 multiple_locations) ([#942](https://github.com/mrauhala/meteocore/issues/942)) ([b963dba](https://github.com/mrauhala/meteocore/commit/b963dba88356852906cbb5216bfcbe6520731cb7))
* **edr:** cube query with resolution-x/y/z on GRIB pressure and model levels ([#938](https://github.com/mrauhala/meteocore/issues/938)) ([e9edd23](https://github.com/mrauhala/meteocore/commit/e9edd2329e519eb8bcdcaa2aa12ccb56e7293286))
* **edr:** EDR GeoJSON output for point queries on station collections ([#941](https://github.com/mrauhala/meteocore/issues/941)) ([5cd103f](https://github.com/mrauhala/meteocore/commit/5cd103fa82cbba90e7a4b476f4b65b8b5796fbdb))
* **edr:** trajectory along-path sampling on GRIB, QueryData and Zarr, LINESTRING Z/M/ZM ([#937](https://github.com/mrauhala/meteocore/issues/937)) ([c250b68](https://github.com/mrauhala/meteocore/commit/c250b681501492ef826ea319000c53ebda78f474))


### Bug Fixes

* **server:** spawn CAP poll loops at boot and shut down cap/postgis/nowcast gracefully ([#688](https://github.com/mrauhala/meteocore/issues/688)) ([f0136cd](https://github.com/mrauhala/meteocore/commit/f0136cd54bf1e5b956505cbe7e237d2e43345830))
* **render:** key rendered caches on the engine's content version (stale CAP tiles) ([#701](https://github.com/mrauhala/meteocore/issues/701)) ([9079e79](https://github.com/mrauhala/meteocore/commit/9079e79729850461d05c8b4f1f43fe73f9282ecc))
* **cap:** union the per-geocode geometry hints of a multi-zone area ([#704](https://github.com/mrauhala/meteocore/issues/704)) ([e543b5c](https://github.com/mrauhala/meteocore/commit/e543b5c606d80f2ff48bf2ddc94f3f7e3eec1fb7))
* **cap:** correct warning lifecycle and API consistency ([#708](https://github.com/mrauhala/meteocore/issues/708)) ([3bbf5b8](https://github.com/mrauhala/meteocore/commit/3bbf5b8748ce4b299551afc85fb1999022b83d15))
* **cap:** expose future warning times while preserving the current default ([#714](https://github.com/mrauhala/meteocore/issues/714)) ([03b8c4f](https://github.com/mrauhala/meteocore/commit/03b8c4fc07f1642a3485e3550239fb6418dc621a))
* **edr:** bound request work and isolate synchronous queries ([#712](https://github.com/mrauhala/meteocore/issues/712)) ([387c95a](https://github.com/mrauhala/meteocore/commit/387c95a9a1f7242ffb8d4d338e5f58a9ba536ded))
* **render:** bound transient memory across raster APIs ([#713](https://github.com/mrauhala/meteocore/issues/713)) ([5391511](https://github.com/mrauhala/meteocore/commit/5391511ed38dab071d2e4b009708b8ad5c6b2184))
* **nowcast:** retain serving history across compatible reloads ([#732](https://github.com/mrauhala/meteocore/issues/732)) ([5992f92](https://github.com/mrauhala/meteocore/commit/5992f9221820606f3cb0f976d2b3c8d27bfa4dcb))
* **render:** use per-parameter units for styles and legends ([#733](https://github.com/mrauhala/meteocore/issues/733)) ([5652f85](https://github.com/mrauhala/meteocore/commit/5652f850255620718b7cce5519411f99b8655426))
* **edr:** bound location response memory through delivery ([#735](https://github.com/mrauhala/meteocore/issues/735)) ([dbac94b](https://github.com/mrauhala/meteocore/commit/dbac94bd7b0bda3aa8cf5a4c8691db4fb5ac7f5e))
* **grib:** correct field selection, sampling, and cache fills ([#749](https://github.com/mrauhala/meteocore/issues/749)) ([9007544](https://github.com/mrauhala/meteocore/commit/9007544a0b52f4a6cf83874760208a44660b151a))
* **grib:** preserve wgrib2 level identities and summarize warnings ([#752](https://github.com/mrauhala/meteocore/issues/752)) ([135b4d2](https://github.com/mrauhala/meteocore/commit/135b4d2e99ee3c0fb510415e317f8ee5ba70c9a3))
* **zarr:** bound gzip and zstd decode output ([#774](https://github.com/mrauhala/meteocore/issues/774)) ([8a663c4](https://github.com/mrauhala/meteocore/commit/8a663c4484b5fc376725daff2f288a272d4bf426))
* **zarr:** bound Blosc frames and admit decode scratch ([#775](https://github.com/mrauhala/meteocore/issues/775)) ([61e87d4](https://github.com/mrauhala/meteocore/commit/61e87d465dc67733d227ed891ddcb97e5bd23fd7))
* **zarr:** admit cache hits without cold decode workspace ([#776](https://github.com/mrauhala/meteocore/issues/776)) ([4122d9a](https://github.com/mrauhala/meteocore/commit/4122d9a2dd9e4613cf667b8670c262393dc00f29))
* **zarr:** reserve encoded and codec headroom for cold reads ([#781](https://github.com/mrauhala/meteocore/issues/781)) ([61db8a0](https://github.com/mrauhala/meteocore/commit/61db8a0912c66de817ec378114dde0d4bb9a2422))
* **zarr:** avoid duplicate decode reservations for coalesced reads ([#782](https://github.com/mrauhala/meteocore/issues/782)) ([34c04cd](https://github.com/mrauhala/meteocore/commit/34c04cddf66ea01adb519c176340ff2cb5d20cee))
* **zarr:** release Blosc scratch admission after each decode ([#783](https://github.com/mrauhala/meteocore/issues/783)) ([dee3cc4](https://github.com/mrauhala/meteocore/commit/dee3cc477a98d193d9971ce263ebc5c9ef9a15a0))
* **zarr:** release temporary admission between serial chunks ([#784](https://github.com/mrauhala/meteocore/issues/784)) ([331b9c1](https://github.com/mrauhala/meteocore/commit/331b9c157076fc25e6698e65e5a7784193aca799))
* **zarr:** prepay peak scratch for stacked Blosc codecs ([#785](https://github.com/mrauhala/meteocore/issues/785)) ([6802aab](https://github.com/mrauhala/meteocore/commit/6802aab027ff76cfa9fafa29398a8be1c0daad65))
* **preview:** avoid tile requests during initial zoom ([#786](https://github.com/mrauhala/meteocore/issues/786)) ([15ac33f](https://github.com/mrauhala/meteocore/commit/15ac33fe65a85024a0913412e5b0c285e2993632))
* **ogc:** registered link relations, tileset resources and mount-agnostic Maps/Tiles, phase 0 of [#789](https://github.com/mrauhala/meteocore/issues/789) ([#790](https://github.com/mrauhala/meteocore/issues/790)) ([1faf071](https://github.com/mrauhala/meteocore/commit/1faf0711c2e265a47bfc5029da797e682f3861ef))
* **ogc:** valid Common extents for vertical dimensions and CRS84 bounds ([#798](https://github.com/mrauhala/meteocore/issues/798)) ([7b4a80d](https://github.com/mrauhala/meteocore/commit/7b4a80d12df739a7ff97f0b45a271d152b320d90))
* **querydata:** render projected grids such as MEPS ([#799](https://github.com/mrauhala/meteocore/issues/799)) ([15dd7e3](https://github.com/mrauhala/meteocore/commit/15dd7e3502010635fb6605ced1405ef67d9e04a8))
* **querydata:** project LCC grids on the sphere their file declares ([#801](https://github.com/mrauhala/meteocore/issues/801)) ([ac83ca1](https://github.com/mrauhala/meteocore/commit/ac83ca1a1ae77d8d7cfe5e48c2842174cfb19755))
* **ogc:** advertise Maps and Tiles relations in registered form only ([#806](https://github.com/mrauhala/meteocore/issues/806)) ([f12216e](https://github.com/mrauhala/meteocore/commit/f12216ea0b5a3bbac7c1b3befa452e5486e96c49))
* **openapi:** tag every operation so API docs group them per collection ([#812](https://github.com/mrauhala/meteocore/issues/812)) ([017a7ea](https://github.com/mrauhala/meteocore/commit/017a7ea081e14eff10387fef567a27b76bae0054))
* **3dtiles:** the viewer's ?base override selects a same-origin path only ([#814](https://github.com/mrauhala/meteocore/issues/814)) ([dff88f1](https://github.com/mrauhala/meteocore/commit/dff88f134a8e82ee2c7478c2ba4ff6887969aeaf))
* **storage:** hourly prefix patterns, and no poll-time panic on a bad one ([#816](https://github.com/mrauhala/meteocore/issues/816)) ([042e405](https://github.com/mrauhala/meteocore/commit/042e40533e35d5ff830a1ccc387cfb12f6b09ac7))
* **geojson:** match the bbox filter against geometries, not envelopes ([#835](https://github.com/mrauhala/meteocore/issues/835)) ([8f5385f](https://github.com/mrauhala/meteocore/commit/8f5385f9047152c0ede972c9c9afbb07ead11592))
* **3dtiles:** reject an unknown point quantity before render admission ([#837](https://github.com/mrauhala/meteocore/issues/837)) ([b1c59fa](https://github.com/mrauhala/meteocore/commit/b1c59fa2ed2898cfb9d8a1877fc50fd19d91f72c))
* **features:** a single feature takes only f; any other parameter is a 400 ([#842](https://github.com/mrauhala/meteocore/issues/842)) ([935aa5b](https://github.com/mrauhala/meteocore/commit/935aa5b148ecd7217e8b94f4751fed073912e6fa))
* **edr:** unsupported position and area queries answer 404 like radius and trajectory ([#840](https://github.com/mrauhala/meteocore/issues/840)) ([addcdb4](https://github.com/mrauhala/meteocore/commit/addcdb407c1f449a0594c0203400bc9f5ec246f0))
* **mcp:** reject out-of-range limit and samples instead of clamping ([#845](https://github.com/mrauhala/meteocore/issues/845)) ([e5b2609](https://github.com/mrauhala/meteocore/commit/e5b2609adf6a929763a1224cf3b87c2ff065e732))
* **geotiff:** anchor filename templates so partial uploads never match ([#847](https://github.com/mrauhala/meteocore/issues/847)) ([f38073c](https://github.com/mrauhala/meteocore/commit/f38073c7b46ac0a257550ca05fcebf29f150b78d))
* **edr:** QueryData and PostGIS validate coordinates on direct engine calls ([#849](https://github.com/mrauhala/meteocore/issues/849)) ([9371e82](https://github.com/mrauhala/meteocore/commit/9371e82aaf21b517d72f89f70a752282b3fe87a1))
* **features:** datetime filters CSV stations and is a 400 where features have no time ([#843](https://github.com/mrauhala/meteocore/issues/843)) ([8b9ff70](https://github.com/mrauhala/meteocore/commit/8b9ff70ed057b71bb90472aad84d1841f9875022))
* **mcp:** get_cell_track's note follows why the walk stopped ([#844](https://github.com/mrauhala/meteocore/issues/844)) ([73c7a74](https://github.com/mrauhala/meteocore/commit/73c7a740a4f44fc4fda6d57833ba0cd60dd82a91))
* **geotiff:** project a sphere-based LCC on its sphere ([#846](https://github.com/mrauhala/meteocore/issues/846)) ([8b2c141](https://github.com/mrauhala/meteocore/commit/8b2c1411f4112db011665db2d2369d3af1498961))
* **render:** stretch normalized palettes over the style's range ([#848](https://github.com/mrauhala/meteocore/issues/848)) ([d11d321](https://github.com/mrauhala/meteocore/commit/d11d321634169c9fd75f2b169da8d0504d3536a9))
* **cap:** over max_alerts, evict upcoming and least severe warnings first ([#851](https://github.com/mrauhala/meteocore/issues/851)) ([ec01301](https://github.com/mrauhala/meteocore/commit/ec0130163c0c3d8fe2623fca0da26890691e463c))
* **mcp:** flag a future `at` and apply min_significance before paging ([#860](https://github.com/mrauhala/meteocore/issues/860)) ([6aa05ac](https://github.com/mrauhala/meteocore/commit/6aa05ac7a3ea4c25148866446b37a3cba041a812))
* **claude:** lint only this worktree's code in issue-batch's shared target dir ([#862](https://github.com/mrauhala/meteocore/issues/862)) ([a2cb10d](https://github.com/mrauhala/meteocore/commit/a2cb10dae329cf7ae391cadb790d79685540299c))
* **cap:** keep an advertised TIME instant inside every warning window ([#864](https://github.com/mrauhala/meteocore/issues/864)) ([dd17550](https://github.com/mrauhala/meteocore/commit/dd17550c45b33a5826988a448a61ff0e37d5f2d5))
* **claude:** issue-batch lessons from its first run ([#869](https://github.com/mrauhala/meteocore/issues/869)) ([2a89601](https://github.com/mrauhala/meteocore/commit/2a89601f87d913a46d4485be4c525db52fa2eeef))
* **render:** rescale a palette onto a style range entirely outside its values ([#873](https://github.com/mrauhala/meteocore/issues/873)) ([e8235ea](https://github.com/mrauhala/meteocore/commit/e8235ea223f645e579a8d07920f596aa1bdee4c3))
* **scripts:** name offending files in the multi-line safety-check passes ([#880](https://github.com/mrauhala/meteocore/issues/880)) ([da0407e](https://github.com/mrauhala/meteocore/commit/da0407e7904feb5503856792ecdf28c3817cb957))
* **engine-csv:** warn when a CSV file mixes UTC offsets ([#883](https://github.com/mrauhala/meteocore/issues/883)) ([3e80639](https://github.com/mrauhala/meteocore/commit/3e80639620cd38bb6f0675d0413c7d33b3b9fc4a))
* **mcp:** walk get_cell_track by retained frames with a by-id lookup ([#887](https://github.com/mrauhala/meteocore/issues/887)) ([1f2202c](https://github.com/mrauhala/meteocore/commit/1f2202c234de08dd9273001b3206138b406e8332))
* **render:** give GRIB upper-air and surface-pressure fields their own default styles ([#885](https://github.com/mrauhala/meteocore/issues/885)) ([baca7a9](https://github.com/mrauhala/meteocore/commit/baca7a9f0410698d26be73f01e9f234ea4ad436d))
* **engine-geotiff:** enforce the EDR area budget across timesteps, 400 not nulls ([#888](https://github.com/mrauhala/meteocore/issues/888)) ([dced18e](https://github.com/mrauhala/meteocore/commit/dced18edb6373f0cf72f629af47b959db7f7ca5e))
* **engine-odim:** antimeridian-aware WGS84 envelope for composites ([#891](https://github.com/mrauhala/meteocore/issues/891)) ([fb01004](https://github.com/mrauhala/meteocore/commit/fb010040149a178a01d87caf1634f2fb833a44e8))
* **engine-zarr:** return exact unaligned byte ranges from Blosc partial decoding ([#890](https://github.com/mrauhala/meteocore/issues/890)) ([8aeb79b](https://github.com/mrauhala/meteocore/commit/8aeb79ba98245552815c5da67776c07aef03420b))
* **core:** keep global grids registered across the pole in projected views ([#896](https://github.com/mrauhala/meteocore/issues/896)) ([02cfdcd](https://github.com/mrauhala/meteocore/commit/02cfdcda171d1fccbb5fc92f0317d407232132e4))
* **api-maps:** accept a CRS84 bbox crossing the antimeridian ([#903](https://github.com/mrauhala/meteocore/issues/903)) ([74ffd05](https://github.com/mrauhala/meteocore/commit/74ffd05b2980ed7a8ca18cbfc4748d6b7919a2b6))
* **satellite:** drop scans that leave the window and keep in-window scans resident ([#914](https://github.com/mrauhala/meteocore/issues/914)) ([83095c1](https://github.com/mrauhala/meteocore/commit/83095c19f30ef53017984e874105f37f3c2c5ed1))
* **satellite:** stop a reload's backfill from blanking the next scan ([#917](https://github.com/mrauhala/meteocore/issues/917)) ([57fa43b](https://github.com/mrauhala/meteocore/commit/57fa43be479a1a14647daf35faa455a4c4877a79))
* **edr:** title, description and crs_details on every data query link ([#935](https://github.com/mrauhala/meteocore/issues/935)) ([4896d30](https://github.com/mrauhala/meteocore/commit/4896d3081f472fd2da6a4a5a45cc87a416375c2b))
* **edr:** RFC 3339 instance ids per the MetOcean EDR profile ([#949](https://github.com/mrauhala/meteocore/issues/949)) ([f050e0e](https://github.com/mrauhala/meteocore/commit/f050e0ebd4e14e1b154452d0c5ed3bd6aaaa8478))
* **maps:** optional bbox, subset, center, scale-denominator and map response headers ([#952](https://github.com/mrauhala/meteocore/issues/952)) ([9dd65e2](https://github.com/mrauhala/meteocore/commit/9dd65e211b94fffa57b8bb62e18999e58931d70d))
* **conformance:** declare Maps Tilesets and Tiles DateTime, with the map and vector tile parameters they require ([#955](https://github.com/mrauhala/meteocore/issues/955)) ([8252e60](https://github.com/mrauhala/meteocore/commit/8252e60662c244c232c082d270ef7009fb37b09f))


### Performance Improvements

* **wms:** reuse tiles for EPSG:3067 and EPSG:3035 viewports ([#734](https://github.com/mrauhala/meteocore/issues/734)) ([ea2f528](https://github.com/mrauhala/meteocore/commit/ea2f5284aeb9935c769c46d5a33e1a61ab190a2e))
* **geotiff:** add opt-in bounded COG range batching ([#736](https://github.com/mrauhala/meteocore/issues/736)) ([89fc5eb](https://github.com/mrauhala/meteocore/commit/89fc5eb101429c1c2143351e999959074fa29fa5))
* **grib:** halve decoded grid buffers while preserving query precision ([#751](https://github.com/mrauhala/meteocore/issues/751)) ([0e1cd1d](https://github.com/mrauhala/meteocore/commit/0e1cd1d06457e2afad8c94a7300d1a70cd05adee))
* **grib:** batch position sampling and parallelize field reads ([#753](https://github.com/mrauhala/meteocore/issues/753)) ([011eb3a](https://github.com/mrauhala/meteocore/commit/011eb3a1e265b4e9fc7bbca9b9ed4b00041cd769))
* **grib:** download index sidecars concurrently ([#754](https://github.com/mrauhala/meteocore/issues/754)) ([363ad2b](https://github.com/mrauhala/meteocore/commit/363ad2bcfcdc51ad082526a79d8b48291a89c25b))
* **grib:** batch metadata probes using header ranges ([#755](https://github.com/mrauhala/meteocore/issues/755)) ([0a501ad](https://github.com/mrauhala/meteocore/commit/0a501ad346b153a71650300d7b75174ad0d1d466))
* **grib:** batch area and radius field reads ([#756](https://github.com/mrauhala/meteocore/issues/756)) ([2e4c363](https://github.com/mrauhala/meteocore/commit/2e4c3633321c93516d4e6c17eb68a454f8bad10a))
* **grib:** cache compressed messages across grid evictions ([#757](https://github.com/mrauhala/meteocore/issues/757)) ([e03e3a3](https://github.com/mrauhala/meteocore/commit/e03e3a3a34f3676da3ee2eb123bf81d089d98fc2))
* **grib:** cache discovery metadata and expose vertical axes in HTML ([#758](https://github.com/mrauhala/meteocore/issues/758)) ([4d23b3f](https://github.com/mrauhala/meteocore/commit/4d23b3f7e006e6f4a0b63b773e9fd7ebf2ea0bfb))
* **querydata:** render projected sources through the projection grid ([#836](https://github.com/mrauhala/meteocore/issues/836)) ([d45de92](https://github.com/mrauhala/meteocore/commit/d45de920c675eab76a44f1a5bfe6b60cd3ad9f24))
* **grib:** parse time_window once at load ([#850](https://github.com/mrauhala/meteocore/issues/850)) ([2c3b777](https://github.com/mrauhala/meteocore/commit/2c3b777d3029a09a923d5b19e89fc118f6e45355))
* **3dtiles:** move points and meshes onto a 3D content pool ([#861](https://github.com/mrauhala/meteocore/issues/861)) ([7177efa](https://github.com/mrauhala/meteocore/commit/7177efab3055e3d8ec2386ef8bc20af19e50bad4))
* **geotiff:** preload STAC item metadata in the poll cycle ([#874](https://github.com/mrauhala/meteocore/issues/874)) ([cce2965](https://github.com/mrauhala/meteocore/commit/cce2965e34f3f82316d13d34a6671be53a0eece1))
* **engine-geotiff:** cache decoded remote COG tiles across meta-tiles ([#875](https://github.com/mrauhala/meteocore/issues/875)) ([94ded6c](https://github.com/mrauhala/meteocore/commit/94ded6cc6e9b0edb6d231664da2ffa5caeae22f0))
* **nowcast:** sub-pixel motion vectors, local outlier gate, unsmoothed measured blocks ([#877](https://github.com/mrauhala/meteocore/issues/877)) ([fbf0299](https://github.com/mrauhala/meteocore/commit/fbf0299c3ebbfe23433cc448e2056f3242c82533))
* **render:** compact F32 raster values, produced by the GRIB map path ([#878](https://github.com/mrauhala/meteocore/issues/878)) ([04a76fb](https://github.com/mrauhala/meteocore/commit/04a76fb665dd7dd6f8595ce57df42e5e109b04ed))
* **querydata:** sample the grid extents once at load instead of per request ([#884](https://github.com/mrauhala/meteocore/issues/884)) ([319123b](https://github.com/mrauhala/meteocore/commit/319123b848cc0f31a3afb9f25d4dc0979b40f326))
* **render:** lossless WebP at effort 25, 1.6–3.2× faster to encode ([#916](https://github.com/mrauhala/meteocore/issues/916)) ([f1f35b8](https://github.com/mrauhala/meteocore/commit/f1f35b83de6ce90500ca9dc6c948cab1fc1c5395))


### config

* add ECMWF AIFS GRIB collection ([#761](https://github.com/mrauhala/meteocore/issues/761)) ([cc1b230](https://github.com/mrauhala/meteocore/commit/cc1b230e32db84b9898766a84efa797d0784d88e))
* enable IFS pressure levels, gusts and most-unstable CAPE ([#762](https://github.com/mrauhala/meteocore/issues/762)) ([b469319](https://github.com/mrauhala/meteocore/commit/b469319824a6e55be4df744e1d2d0b91ab2509e1))


### nowcast

* verify the production motion estimator alongside the baseline ([#730](https://github.com/mrauhala/meteocore/issues/730)) ([aa0dc9b](https://github.com/mrauhala/meteocore/commit/aa0dc9b6657bc6327674dc7939a979baf877ad02))

## [0.9.0](https://github.com/mrauhala/meteocore/compare/v0.8.1...v0.9.0) (2026-09-11)


### Features

* **cells:** significance ranking + fact sheets for tracked storm cells ([#602](https://github.com/mrauhala/meteocore/issues/602)) ([6f5e99b](https://github.com/mrauhala/meteocore/commit/6f5e99bcb1e48b99047374612be7d05f850d90d0))
* **nowcast:** impact context — what a cell is over and heading toward ([#603](https://github.com/mrauhala/meteocore/issues/603)) ([463e2ce](https://github.com/mrauhala/meteocore/commit/463e2ceeac772155c5ad2208a33b85eed716f16b))
* **features:** sortby on /items, and stop ignoring it silently ([#606](https://github.com/mrauhala/meteocore/issues/606)) ([727d9d9](https://github.com/mrauhala/meteocore/commit/727d9d96a3e7945b7bfd7825c437f54e6df30ddd))
* **mcp:** Model Context Protocol tools over tracked storm cells ([#608](https://github.com/mrauhala/meteocore/issues/608)) ([32209d3](https://github.com/mrauhala/meteocore/commit/32209d3d80714780f11584866da46fa51864856b))
* **cells:** demote persistent stationary echoes as likely clutter ([#614](https://github.com/mrauhala/meteocore/issues/614)) ([#615](https://github.com/mrauhala/meteocore/issues/615)) ([0789ff4](https://github.com/mrauhala/meteocore/commit/0789ff4fe5ca85000d4766e3bea6be4e2c368488))
* **cells:** lightning density, first flash, and jump magnitude in sigma ([#617](https://github.com/mrauhala/meteocore/issues/617)) ([e26be63](https://github.com/mrauhala/meteocore/commit/e26be6380342c03bdcc851663e3598586d9a1c88))
* **cells:** IC/CG split and CG polarity per storm cell ([#616](https://github.com/mrauhala/meteocore/issues/616) part 2) ([#618](https://github.com/mrauhala/meteocore/issues/618)) ([cad2dc0](https://github.com/mrauhala/meteocore/commit/cad2dc0fe5373c9f41719ece142a8066afa1d8e1))
* **cells:** path straightness and net displacement, so track_age stops being evidence ([#629](https://github.com/mrauhala/meteocore/issues/629)) ([#631](https://github.com/mrauhala/meteocore/issues/631)) ([90d19c6](https://github.com/mrauhala/meteocore/commit/90d19c6cf518839ac774c802ea2398c5928b843a))
* **mcp:** make the advertised sortable properties reachable ([#630](https://github.com/mrauhala/meteocore/issues/630)) ([#632](https://github.com/mrauhala/meteocore/issues/632)) ([388d04e](https://github.com/mrauhala/meteocore/commit/388d04e0ba847f23f6236d30394fa2511077f0c6))
* **cells:** births, deaths, pass-2 matches and velocity clamps as /metrics counters ([#643](https://github.com/mrauhala/meteocore/issues/643)) ([#656](https://github.com/mrauhala/meteocore/issues/656)) ([d899fd8](https://github.com/mrauhala/meteocore/commit/d899fd8d620263d2592d21bc5a6094132248db52))
* **cells:** nearest radar, range and lowest-beam height per storm cell ([#642](https://github.com/mrauhala/meteocore/issues/642)) ([#658](https://github.com/mrauhala/meteocore/issues/658)) ([c91af8a](https://github.com/mrauhala/meteocore/commit/c91af8ab1cdaedf80a0a0a5b95e2c60a81a0b811))
* **nowcast:** serve the motion field as EDR motion_u/motion_v/motion_quality ([#661](https://github.com/mrauhala/meteocore/issues/661)) ([#662](https://github.com/mrauhala/meteocore/issues/662)) ([1905b34](https://github.com/mrauhala/meteocore/commit/1905b34ecb2a7e9676119697c5df07d59345d801))
* **edr:** radius query type on every area-capable engine ([#513](https://github.com/mrauhala/meteocore/issues/513)) ([#670](https://github.com/mrauhala/meteocore/issues/670)) ([4363d2b](https://github.com/mrauhala/meteocore/commit/4363d2bdc160e3014bac4699a97ad2526cd1585d))
* **querydata:** EDR area and radius queries; api-edr README as the EDR status page ([#672](https://github.com/mrauhala/meteocore/issues/672)) ([1f4d030](https://github.com/mrauhala/meteocore/commit/1f4d03019fbe704b2b5a2bb377acf7b726c0f3e7))
* **zarr:** EDR area and radius queries ([#674](https://github.com/mrauhala/meteocore/issues/674)) ([76d7c30](https://github.com/mrauhala/meteocore/commit/76d7c30ff9f2e2dfe2dac4f675e4f6c4fd81f1af))
* **zarr:** forecast model runs as EDR instances and DIM_REFERENCE_TIME ([#337](https://github.com/mrauhala/meteocore/issues/337)) ([#677](https://github.com/mrauhala/meteocore/issues/677)) ([0423c54](https://github.com/mrauhala/meteocore/commit/0423c548f38d0c06b953da89b50e2cba73383ab1))


### Bug Fixes

* **clippy:** chunks_exact -> as_chunks across the workspace ([#607](https://github.com/mrauhala/meteocore/issues/607)) ([85ea8ba](https://github.com/mrauhala/meteocore/commit/85ea8ba286df64b0d0890a03c12d92cd5a662441))
* **mcp:** accept the deployment's own Host, not just loopback ([#609](https://github.com/mrauhala/meteocore/issues/609)) ([226a1ef](https://github.com/mrauhala/meteocore/commit/226a1ef804adb57bccca02cfa06ee95e07217f79))
* **cells:** stop asserting flags that were never computable ([#626](https://github.com/mrauhala/meteocore/issues/626)) ([31c8829](https://github.com/mrauhala/meteocore/commit/31c8829cdb98726a8ac3977d5d35ed999e6fb71c))
* **cells:** a cell with no strikes has a zero split, not an unknown one ([#628](https://github.com/mrauhala/meteocore/issues/628)) ([adfd68b](https://github.com/mrauhala/meteocore/commit/adfd68bba268e61e22922ac1a1132c9533f49d17))
* **cells:** damp severity and trend flapping on coherent tracks ([#623](https://github.com/mrauhala/meteocore/issues/623)) ([#627](https://github.com/mrauhala/meteocore/issues/627)) ([1893dac](https://github.com/mrauhala/meteocore/commit/1893dacf52784873ec2fa179272da25c4fc1944b))
* **cells:** clutter must not flag an echo that travelled, and ranks must not hole ([#637](https://github.com/mrauhala/meteocore/issues/637)) ([653f28a](https://github.com/mrauhala/meteocore/commit/653f28a9c73c9e5c3255c33a8cb86f6a9c80b0a9))
* **cells:** match on size and intensity similarity, not centroid distance alone ([#639](https://github.com/mrauhala/meteocore/issues/639)) ([#655](https://github.com/mrauhala/meteocore/issues/655)) ([96a3d0e](https://github.com/mrauhala/meteocore/commit/96a3d0e76c20ff5daf7c691b6c361e2822dcc3b7))
* **cells:** predict aged tracks with their own velocity, not the ambient field ([#639](https://github.com/mrauhala/meteocore/issues/639)) ([#657](https://github.com/mrauhala/meteocore/issues/657)) ([becd1bb](https://github.com/mrauhala/meteocore/commit/becd1bbffd53938c4b0d7f8fccbd3c62f29f0fbd))
* **cells:** rank on the rounded significance, so page order and rank agree ([#644](https://github.com/mrauhala/meteocore/issues/644)) ([#659](https://github.com/mrauhala/meteocore/issues/659)) ([4bb1a05](https://github.com/mrauhala/meteocore/commit/4bb1a0565242a955026d8a02588e21b771e2e3e4))
* **cells:** flags become bonus terms outside the denominator; trend is signed and calibrated ([#645](https://github.com/mrauhala/meteocore/issues/645)) ([#660](https://github.com/mrauhala/meteocore/issues/660)) ([dcb8a1d](https://github.com/mrauhala/meteocore/commit/dcb8a1da219cfa7619098a8f016da90823322b5d))
* **grib:** wrap longitude in extract_bbox; area queries on 180°-first global grids 502'd ([#663](https://github.com/mrauhala/meteocore/issues/663)) ([#664](https://github.com/mrauhala/meteocore/issues/664)) ([4253d39](https://github.com/mrauhala/meteocore/commit/4253d39133a838e8a97e6d8272b094b641b54fc1))
* **edr:** declare EDR 1.1 queries/html/oas30 conformance classes; drop bogus PostGIS `location` query type ([#669](https://github.com/mrauhala/meteocore/issues/669)) ([769cf39](https://github.com/mrauhala/meteocore/commit/769cf3924a3ece73a4935036a1a601574f3843fd))
* **edr:** area/radius mask the polygon on GRIB, nowcast and PostGIS observations mode ([#671](https://github.com/mrauhala/meteocore/issues/671)) ([#678](https://github.com/mrauhala/meteocore/issues/678)) ([b4f03d2](https://github.com/mrauhala/meteocore/commit/b4f03d261678a14524202a011e3d3de5d28ea75c))


### security

* **deps:** clear all RustSec advisories and gate on cargo-audit ([#595](https://github.com/mrauhala/meteocore/issues/595)) ([2ee3813](https://github.com/mrauhala/meteocore/commit/2ee381395c068ab9c8cdeb60193380b2a64904c3))

## [0.8.1](https://github.com/mrauhala/meteocore/compare/v0.8.0...v0.8.1) (2026-08-18)


### Bug Fixes

* **docker:** pin builder+runtime to one Debian release (trixie) — glibc mismatch ([#582](https://github.com/mrauhala/meteocore/issues/582)) ([ea32212](https://github.com/mrauhala/meteocore/commit/ea32212a137a1d7ff6d1a4846794eadeef137877))

## [0.8.0](https://github.com/mrauhala/meteocore/compare/v0.7.0...v0.8.0) (2026-08-17)


### Features

* **api-edr:** CoverageJSON Point domain type for scattered events ([#505](https://github.com/mrauhala/meteocore/issues/505)) ([a7f452e](https://github.com/mrauhala/meteocore/commit/a7f452e))
* **api:** Cache-Control + ETag/If-None-Match on EDR and Features responses ([#555](https://github.com/mrauhala/meteocore/issues/555)) ([d4a5cf7](https://github.com/mrauhala/meteocore/commit/d4a5cf7))
* **api:** machine-readable legend JSON — WMS FORMAT=application/json, Maps/Tiles /legend ([#563](https://github.com/mrauhala/meteocore/issues/563)) ([074d883](https://github.com/mrauhala/meteocore/commit/074d883))
* **core,render:** bundles v2 — per-parameter styles in bundles, slot-wise merge ([#561](https://github.com/mrauhala/meteocore/issues/561)) ([646ea2f](https://github.com/mrauhala/meteocore/commit/646ea2f))
* **core,render:** style name defaults to colormap reference, title to palette title ([#569](https://github.com/mrauhala/meteocore/issues/569)) ([f616828](https://github.com/mrauhala/meteocore/commit/f61682850627154e40fd93ac7f2a3955cb86335b))
* **edr:** draw the PVOL cross-section lowest-beam coverage floor ([#514](https://github.com/mrauhala/meteocore/issues/514)) ([#581](https://github.com/mrauhala/meteocore/issues/581)) ([21ad6d8](https://github.com/mrauhala/meteocore/commit/21ad6d89f04c9b5d3489017e8d9c54dc826fda0f))
* **engine-nowcast:** cell intelligence — severity rank, tracks, deviant-mover flag ([#545](https://github.com/mrauhala/meteocore/issues/545)) ([0d68208](https://github.com/mrauhala/meteocore/commit/0d68208a269228028b21976defea82754024b1cb))
* **engine-nowcast:** growth/decay profile mechanism (off by default — scene-wide gate failed) ([#547](https://github.com/mrauhala/meteocore/issues/547)) ([ae4a20c](https://github.com/mrauhala/meteocore/commit/ae4a20c6e5105f00ceb5f4d70dc304bb429cde02))
* **engine-nowcast:** motion stabilization — multi-pair estimation + cross-generation EMA ([#530](https://github.com/mrauhala/meteocore/issues/530)) ([9e140f8](https://github.com/mrauhala/meteocore/commit/9e140f8))
* **engine-nowcast:** object-based verification harness + per-generation skill logging ([#543](https://github.com/mrauhala/meteocore/issues/543)) ([a0e7316](https://github.com/mrauhala/meteocore/commit/a0e7316d059b0de8290d9536eba316055bc83bfb))
* **engine-nowcast:** per-cell growth/decay tendencies (v2.3 iteration 1, draft) ([#548](https://github.com/mrauhala/meteocore/issues/548)) ([b9c2ab8](https://github.com/mrauhala/meteocore/commit/b9c2ab8))
* **engine-nowcast:** phase-0 motion + advection + skill core ([#525](https://github.com/mrauhala/meteocore/issues/525)) ([7e41a83](https://github.com/mrauhala/meteocore/commit/7e41a83))
* **engine-nowcast:** phase-1 derived-collection engine — WMS/Maps/Tiles serving ([#527](https://github.com/mrauhala/meteocore/issues/527)) ([b96fa44](https://github.com/mrauhala/meteocore/commit/b96fa446bc22c43b2bec9e5bc98bb14c852ea3f6))
* **engine-postgis:** age-colored lightning WMS/Maps/Tiles layer for the events shape ([#509](https://github.com/mrauhala/meteocore/issues/509)) ([353dc9c](https://github.com/mrauhala/meteocore/commit/353dc9c2314edce0d5e35214020d6ba70356b956))
* **engine-postgis:** events shape — EDR area queries for non-station event tables ([#506](https://github.com/mrauhala/meteocore/issues/506)) ([fe027af](https://github.com/mrauhala/meteocore/commit/fe027af))
* **engine-postgis:** response-value budget replaces the 500-station area cap ([#500](https://github.com/mrauhala/meteocore/issues/500)) ([08953ac](https://github.com/mrauhala/meteocore/commit/08953ac))
* **grafana:** Nowcast + EDR hot-path rows; memory & postgis panel upgrades ([#552](https://github.com/mrauhala/meteocore/issues/552)) ([9cdc42c](https://github.com/mrauhala/meteocore/commit/9cdc42c))
* **nowcast:** per-cell lightning join — flash rate + Schultz jump flag ([#550](https://github.com/mrauhala/meteocore/issues/550)) ([fef1e71](https://github.com/mrauhala/meteocore/commit/fef1e719aa331829607f760dc9797c71e8f94fde))
* **observability:** redesigned Grafana dashboard + PVOL pixel-cache eviction metrics ([#469](https://github.com/mrauhala/meteocore/issues/469), [#476](https://github.com/mrauhala/meteocore/issues/476)) ([#477](https://github.com/mrauhala/meteocore/issues/477)) ([39e5b8e](https://github.com/mrauhala/meteocore/commit/39e5b8e699577e13f31df8a011e45045f00b58ef))
* **render,core,server:** built-in per-parameter default styles ([#320](https://github.com/mrauhala/meteocore/issues/320)) ([#562](https://github.com/mrauhala/meteocore/issues/562)) ([11e36e4](https://github.com/mrauhala/meteocore/commit/11e36e4788b6f151abc53e8c5a00367622d2feee))
* **render:** GRLevelX / RadarScope .pal palette import ([#570](https://github.com/mrauhala/meteocore/issues/570)) ([7a4e219](https://github.com/mrauhala/meteocore/commit/7a4e219597ef0622d702d6f23309f82c185cd224))
* **render:** named Palette model + single builtin colormap table ([#558](https://github.com/mrauhala/meteocore/issues/558)) ([c97ddb1](https://github.com/mrauhala/meteocore/commit/c97ddb170dccaaae7edb1af2357f33b717bcd3cb))
* **render:** single StyleContext resolver, styles built once for WMS/Maps/Tiles/EDR ([#559](https://github.com/mrauhala/meteocore/issues/559)) ([e201bca](https://github.com/mrauhala/meteocore/commit/e201bca2a4083c1aef36529769c575b415bc6a68))
* **server:** extend the filesystem watcher to colormaps_dir ([#571](https://github.com/mrauhala/meteocore/issues/571)) ([#579](https://github.com/mrauhala/meteocore/issues/579)) ([d43d920](https://github.com/mrauhala/meteocore/commit/d43d92069dd8a821ba42f8c4b02214f12f21cd8a))
* **server:** user-defined colormaps — [[colormaps]], colormaps_dir, cpt/GDAL/SLD import ([#560](https://github.com/mrauhala/meteocore/issues/560)) ([361d692](https://github.com/mrauhala/meteocore/commit/361d6923b45b4919476f86a40d11c5c28c0662fc))


### Bug Fixes

* **api-edr:** 500 instead of request-path panic on registry divergence ([#479](https://github.com/mrauhala/meteocore/issues/479)) ([#483](https://github.com/mrauhala/meteocore/issues/483)) ([1e7929c](https://github.com/mrauhala/meteocore/commit/1e7929c))
* **api-edr:** breached postgis area/row caps are HTTP 400, not opaque 500 ([#497](https://github.com/mrauhala/meteocore/issues/497)) ([6fda38e](https://github.com/mrauhala/meteocore/commit/6fda38e))
* **api-features:** emit items timeStamp at seconds precision with Z suffix ([#556](https://github.com/mrauhala/meteocore/issues/556)) ([673859d](https://github.com/mrauhala/meteocore/commit/673859d))
* **api:** 400 on unknown parameter-name in Maps/Tiles legend endpoints ([#568](https://github.com/mrauhala/meteocore/issues/568)) ([b7dff62](https://github.com/mrauhala/meteocore/commit/b7dff62))
* **api:** key rendered/meta-tile caches on the concrete latest run, not None ([#526](https://github.com/mrauhala/meteocore/issues/526)) ([99e7c6a](https://github.com/mrauhala/meteocore/commit/99e7c6a))
* **api:** per-parameter styles reach Maps/Tiles, WMS legends and GetCapabilities ([#566](https://github.com/mrauhala/meteocore/issues/566)) ([7a117b6](https://github.com/mrauhala/meteocore/commit/7a117b6))
* **ci:** cut release tags deterministically from the manifest ([#220](https://github.com/mrauhala/meteocore/issues/220)) ([#489](https://github.com/mrauhala/meteocore/issues/489)) ([ee14d1f](https://github.com/mrauhala/meteocore/commit/ee14d1f))
* **engine-nowcast:** emit cell-feature values at meaningful precision ([#554](https://github.com/mrauhala/meteocore/issues/554)) ([effdb0f](https://github.com/mrauhala/meteocore/commit/effdb0f))
* **engine-nowcast:** speed-based track gates + velocity clamp — kills 200 km/h phantom cells ([#553](https://github.com/mrauhala/meteocore/issues/553)) ([f019bb0](https://github.com/mrauhala/meteocore/commit/f019bb0))
* **engine-odim:** clear air is a measurement — z-pinned EDR series no longer 404s ([#495](https://github.com/mrauhala/meteocore/issues/495)) ([b8c4b34](https://github.com/mrauhala/meteocore/commit/b8c4b34))
* **engine-postgis:** surface the real DB error in metadata refresh ([#436](https://github.com/mrauhala/meteocore/issues/436)) ([#484](https://github.com/mrauhala/meteocore/issues/484)) ([94af4d1](https://github.com/mrauhala/meteocore/commit/94af4d1))
* **engines:** emit feature-property timestamps at seconds precision with Z suffix ([#557](https://github.com/mrauhala/meteocore/issues/557)) ([53aa465](https://github.com/mrauhala/meteocore/commit/53aa465))
* **render:** key raster caches on the RESOLVED timestep, not the requested time ([#508](https://github.com/mrauhala/meteocore/issues/508)) ([67c62f3](https://github.com/mrauhala/meteocore/commit/67c62f3))
* **render:** pal values below the lowest entry render transparent ([#572](https://github.com/mrauhala/meteocore/issues/572)) ([7c848c0](https://github.com/mrauhala/meteocore/commit/7c848c0))
* geo/XML safety tripwire in CI + three leftover Web Mercator copies ([#482](https://github.com/mrauhala/meteocore/issues/482)) ([#485](https://github.com/mrauhala/meteocore/issues/485)) ([61e1f2f](https://github.com/mrauhala/meteocore/commit/61e1f2f))


### Performance Improvements

* **engine-nowcast:** O(leads) trajectory integration — 6-12× faster generations ([#529](https://github.com/mrauhala/meteocore/issues/529)) ([2b9c03c](https://github.com/mrauhala/meteocore/commit/2b9c03c))
* **render:** pixel-proportional meta-tile budget instead of fixed 256-tile cap ([#491](https://github.com/mrauhala/meteocore/issues/491)) ([#492](https://github.com/mrauhala/meteocore/issues/492)) ([db87f90](https://github.com/mrauhala/meteocore/commit/db87f90f976e7cc5cb7f46fa5284c8813777b20e))
* **server:** incremental reload — rebuild only changed collections, keep unchanged engines live ([#576](https://github.com/mrauhala/meteocore/issues/576)) ([26ca8c6](https://github.com/mrauhala/meteocore/commit/26ca8c6ec387e0503896a8faf1763ffbbd407991))
* **server:** jemalloc global allocator + process/allocator memory gauges ([#493](https://github.com/mrauhala/meteocore/issues/493)) ([#494](https://github.com/mrauhala/meteocore/issues/494)) ([eab5447](https://github.com/mrauhala/meteocore/commit/eab5447ca869ef1b8c15085bc1f91a0cade1c9d7))


## [0.7.0](https://github.com/mrauhala/meteocore/compare/v0.6.0...v0.7.0) (2026-07-05)


### Features

* **3dtiles:** echo-top API representation + viewer toggle + reflectivity-scaled point size ([#370](https://github.com/mrauhala/meteocore/issues/370)) ([a30c4cf](https://github.com/mrauhala/meteocore/commit/a30c4cfee8e098242d936d3d68d6ae8556bd2f20))
* **api-3dtiles:** OGC 3D Tiles HTTP service ([#349](https://github.com/mrauhala/meteocore/issues/349)) ([#354](https://github.com/mrauhala/meteocore/issues/354)) ([4fc6053](https://github.com/mrauhala/meteocore/commit/4fc605394a6f9214270209b662b851854cf14dbb))
* **config:** per-collection keywords + license across all APIs ([#324](https://github.com/mrauhala/meteocore/issues/324)) ([f704cba](https://github.com/mrauhala/meteocore/commit/f704cbad8c2f2b4db05edb4f6b85c59c423ffa43))
* **ds-core,engine-odim:** storm-cell extraction + tracking core ([#367](https://github.com/mrauhala/meteocore/issues/367), 1/4) ([#404](https://github.com/mrauhala/meteocore/issues/404)) ([d926905](https://github.com/mrauhala/meteocore/commit/d9269056e8a18472c909e3841f98689e57aaa3d8))
* **edr:** model-run support — EDR instances + shared run machinery ([#337](https://github.com/mrauhala/meteocore/issues/337)) ([#338](https://github.com/mrauhala/meteocore/issues/338)) ([5491687](https://github.com/mrauhala/meteocore/commit/549168760880381af460c7ef0071bd3d865b0485))
* **engine-cap:** CAP v1.2 alert engine — Features + vector→raster WMS/Maps/Tiles ([#396](https://github.com/mrauhala/meteocore/issues/396)) ([#430](https://github.com/mrauhala/meteocore/issues/430)) ([26f11b9](https://github.com/mrauhala/meteocore/commit/26f11b9d9454b8df4595d712f15262eb0b102bd8))
* **engine-postgis:** background metadata refresh loop ([#110](https://github.com/mrauhala/meteocore/issues/110)) ([#441](https://github.com/mrauhala/meteocore/issues/441)) ([66d4afc](https://github.com/mrauhala/meteocore/commit/66d4afc4b2223ea5d9b3318fcf49666df53c7cf5))
* **engine-postgis:** live health monitoring + ops metrics ([#110](https://github.com/mrauhala/meteocore/issues/110)) ([#445](https://github.com/mrauhala/meteocore/issues/445)) ([225b2d4](https://github.com/mrauhala/meteocore/commit/225b2d4ecc44a9bcd60892c0bc5f9074aa190b2f))
* **engine-zarr:** Icechunk support (read-only, feature-gated) ([#335](https://github.com/mrauhala/meteocore/issues/335)) ([#336](https://github.com/mrauhala/meteocore/issues/336)) ([815b64a](https://github.com/mrauhala/meteocore/commit/815b64ac76b00de1551a2cdc375e02cc4cabafea))
* **engine-zarr:** WMS/Maps/Tiles rendering — Phase 3 ([#125](https://github.com/mrauhala/meteocore/issues/125)) ([#334](https://github.com/mrauhala/meteocore/issues/334)) ([23c3307](https://github.com/mrauhala/meteocore/commit/23c3307f5d91b381dc870b38dc47d7ba9501e1a4))
* **engine-zarr:** Zarr V2/V3 engine — Phase 1 local EDR ([#125](https://github.com/mrauhala/meteocore/issues/125)) ([#332](https://github.com/mrauhala/meteocore/issues/332)) ([88de7e9](https://github.com/mrauhala/meteocore/commit/88de7e908d891cdc582bc41a5e5c71b02822cd21))
* **server,ds-core:** reverse-proxy base URL detection (trust_proxy_headers) ([#12](https://github.com/mrauhala/meteocore/issues/12)) ([#415](https://github.com/mrauhala/meteocore/issues/415)) ([d4b9d8e](https://github.com/mrauhala/meteocore/commit/d4b9d8e05ae8ff9412dadcd2ed9f58354765eb72))
* **server:** auto-collection mode (--auto-collections &lt;dir&gt;) — phase 1 ([#411](https://github.com/mrauhala/meteocore/issues/411)) ([#413](https://github.com/mrauhala/meteocore/issues/413)) ([9006414](https://github.com/mrauhala/meteocore/commit/9006414c2f76702798dd22a15c0a48c6037692a9))
* **server:** CLI startup overrides (--host/--port/--config) + no-config auto-port boot ([#412](https://github.com/mrauhala/meteocore/issues/412)) ([9bcc43d](https://github.com/mrauhala/meteocore/commit/9bcc43d1e251cc47898e293ed0541f95a622fdfe))


### Bug Fixes

* **engine-odim,ds-render:** neutral, connected storm-cell track trails ([#367](https://github.com/mrauhala/meteocore/issues/367)) ([#409](https://github.com/mrauhala/meteocore/issues/409)) ([71c5f91](https://github.com/mrauhala/meteocore/commit/71c5f915d0dc899afd79298ff7ef231b303548c3))
* **server:** collections_dir watcher ignores read events — stops self-reload loop ([#424](https://github.com/mrauhala/meteocore/issues/424)) ([#425](https://github.com/mrauhala/meteocore/issues/425)) ([48316b7](https://github.com/mrauhala/meteocore/commit/48316b7a8b3fdf4d0593dabd4f80f4123b19e127))


### Performance Improvements

* **3dtiles:** content + voxel-grid caches — cached repeats 165× faster ([#378](https://github.com/mrauhala/meteocore/issues/378)) ([9d1e00f](https://github.com/mrauhala/meteocore/commit/9d1e00f995acf8d40e6bc730f786ba0d664b5b0f))
* **engine-geotiff:** decoded-chunk cache for local sources ([#463](https://github.com/mrauhala/meteocore/issues/463)) ([#467](https://github.com/mrauhala/meteocore/issues/467)) ([1bf82bb](https://github.com/mrauhala/meteocore/commit/1bf82bb70235f66d74d9bd98f1c01a8e8308724a))
* **engine-odim COMP:** process-global multi-entry composite LRU ([#212](https://github.com/mrauhala/meteocore/issues/212)) ([#419](https://github.com/mrauhala/meteocore/issues/419)) ([7719780](https://github.com/mrauhala/meteocore/commit/7719780cb8e0ea08834b3f1f6eeb76365e1792e1))
* **server:** reload preserves the warm render caches instead of rebuilding them (closes [#421](https://github.com/mrauhala/meteocore/issues/421)) ([#422](https://github.com/mrauhala/meteocore/issues/422)) ([71d6fed](https://github.com/mrauhala/meteocore/commit/71d6fedae98e4cc40a8a90c3618c565cfd54b420))

## [0.6.0](https://github.com/mrauhala/meteocore/compare/v0.5.1...v0.6.0) (2026-06-04)


### Features

* **api:** align OGC API Maps/Tiles collection metadata with the spec ([#261](https://github.com/mrauhala/meteocore/issues/261)) ([579773f](https://github.com/mrauhala/meteocore/commit/579773f546b9153f1e7410abb20e88554e9be52d))
* **engine-odim:** human-readable PVOL labels + site-prefixed WMS layer titles ([#315](https://github.com/mrauhala/meteocore/issues/315)) ([1c4cfee](https://github.com/mrauhala/meteocore/commit/1c4cfee74cb09c2cb35ad13a8b18db08524d1432))
* **engine-odim:** per-site PVOL collections (model B); param = bare quantity ([#282](https://github.com/mrauhala/meteocore/issues/282)) ([55c4b4f](https://github.com/mrauhala/meteocore/commit/55c4b4f5b4d89ae11be39bbeaa015b5d2fa0740c))
* **engine-odim:** radar sites as an OGC API - Features collection ([#285](https://github.com/mrauhala/meteocore/issues/285)) ([#316](https://github.com/mrauhala/meteocore/issues/316)) ([8c9a2ad](https://github.com/mrauhala/meteocore/commit/8c9a2adf2b143fd5ab913ecfc3bc53e52d9618e0))
* **server:** watch collections_dir and auto-reload on changes ([#318](https://github.com/mrauhala/meteocore/issues/318)) ([#319](https://github.com/mrauhala/meteocore/issues/319)) ([fd946aa](https://github.com/mrauhala/meteocore/commit/fd946aa7e9ee8f597027cc1f1f0c7227e1685397))


### Bug Fixes

* **server:** add WMS latency histogram buckets between 1s and 5s ([#230](https://github.com/mrauhala/meteocore/issues/230)) ([f750a2e](https://github.com/mrauhala/meteocore/commit/f750a2e8e100de17b181733c7060ff3c808af0f3))


### Performance Improvements

* **engine-odim:** lazy PVOL pixel loading — bounded RAM, non-blocking scan ([#290](https://github.com/mrauhala/meteocore/issues/290)) ([dce9cb3](https://github.com/mrauhala/meteocore/commit/dce9cb33b23dce0cde33def67be291631a240a2a))
* **render,api-wms:** internal meta-tiling for Web Mercator WMS GetMap ([#202](https://github.com/mrauhala/meteocore/issues/202)) ([#235](https://github.com/mrauhala/meteocore/issues/235)) ([aee7d5b](https://github.com/mrauhala/meteocore/commit/aee7d5b52ac2b57c2fa5ce165ccdc0d5bf48cc98))
* **server:** wire IntegerLutColorMap into the WMS/Maps/Tiles colorize path ([#250](https://github.com/mrauhala/meteocore/issues/250)) ([ff0d459](https://github.com/mrauhala/meteocore/commit/ff0d459121d51f894291d98a52e6effae4d42628))

## [0.5.1](https://github.com/mrauhala/meteocore/compare/v0.5.0...v0.5.1) (2026-05-24)


### Performance Improvements

* **server,engine-grib:** isolate poll loops from request runtime + skip settled GRIB runs ([#221](https://github.com/mrauhala/meteocore/issues/221)) ([#226](https://github.com/mrauhala/meteocore/issues/226)) ([1e5fb8d](https://github.com/mrauhala/meteocore/commit/1e5fb8dcb3376b9ba3a07d9b587bab62a2d34c78))

## [0.5.0](https://github.com/mrauhala/meteocore/compare/v0.4.0...v0.5.0) (2026-05-19)


### Features

* vertical (elevation/level) dimension for MapEngine + EdrEngine ([#200](https://github.com/mrauhala/meteocore/issues/200)) ([cbd4abd](https://github.com/mrauhala/meteocore/commit/cbd4abd8becb3085ccdf0a1ae780fa814f0b4f75))


### Performance Improvements

* **engine-geotiff:** coarse-grid projection for raster resampling — replaces per-pixel CRS projection in the WMS/Maps/Tiles resampler; ~10× faster TM35FIN renders (68.3 ms → 6.8 ms for a 1024² tile) ([#214](https://github.com/mrauhala/meteocore/issues/214))

## [0.4.0](https://github.com/mrauhala/meteocore/compare/v0.3.0...v0.4.0) (2026-05-18)


### Features

* **engine-odim:** EDR support for the odim-volume engine (M3a) ([#199](https://github.com/mrauhala/meteocore/issues/199)) ([fae2169](https://github.com/mrauhala/meteocore/commit/fae2169300c393768c5da7a294fd4f3fa3c0d58a))
* **engine-odim:** PVOL polar-volume reader + Cartesian display ([#187](https://github.com/mrauhala/meteocore/issues/187)) ([4cb87aa](https://github.com/mrauhala/meteocore/commit/4cb87aa7ac908b2863f3825f42e7db4e0e153ede))
* **engine-odim:** S3 object-store source (Phase 2) ([#182](https://github.com/mrauhala/meteocore/issues/182)) ([9a54d03](https://github.com/mrauhala/meteocore/commit/9a54d0334056daedbd392d10965ddfb2171a2e1d))


### Bug Fixes

* **server:** bind listen port before loading collections ([#191](https://github.com/mrauhala/meteocore/issues/191)) ([2eab30c](https://github.com/mrauhala/meteocore/commit/2eab30c3a02c3d4cc8cf43292e965aa0c64cb9e6))

## [0.3.0](https://github.com/mrauhala/meteocore/compare/v0.2.0...v0.3.0) (2026-05-15)


### Features

* **engine-odim:** EdrEngine — position + area queries (Phase 1.5) ([#177](https://github.com/mrauhala/meteocore/issues/177)) ([cbcd017](https://github.com/mrauhala/meteocore/commit/cbcd017f031aa0dd02137bb809b2f873d1bbd7c3))
* **engine-odim:** ODIM_H5 weather radar engine (Phase 1, MapEngine) ([#176](https://github.com/mrauhala/meteocore/issues/176)) ([253bf54](https://github.com/mrauhala/meteocore/commit/253bf54f9c1989c7d7ee4dcab88a400339c3cf85))
* **preview:** parameter dropdown + bounded time slider ([#157](https://github.com/mrauhala/meteocore/issues/157)) ([7cd874e](https://github.com/mrauhala/meteocore/commit/7cd874e6f720eaad7d8fff2691f08e02e2bea684))

## [0.2.0](https://github.com/mrauhala/meteocore/compare/v0.1.0...v0.2.0) (2026-05-12)


### Features

* add base_url config for absolute links in all API responses ([b13d27c](https://github.com/mrauhala/meteocore/commit/b13d27c728b622ff456496512dd67ec90e248a7a))
* add collection ID and file sizes to log messages ([45e1967](https://github.com/mrauhala/meteocore/commit/45e1967af24f89abfc57e11f6a905f65477073c2))
* add comprehensive Prometheus metrics and reorganize Grafana dashboard ([35a1bca](https://github.com/mrauhala/meteocore/commit/35a1bca01e66558f91e8ef24744b0e7cda2e4543))
* add data staleness tracking to querydata engine ([4a583a1](https://github.com/mrauhala/meteocore/commit/4a583a1d26b38c49d5babaef6321a788d9f4e2d7))
* add dynamic reload, health endpoint, and Prometheus metrics ([e93ec9e](https://github.com/mrauhala/meteocore/commit/e93ec9e1169364d1a5b5e122c02a13d9baf856d4))
* add GeoJSON engine with multi-collection support ([7f6f11b](https://github.com/mrauhala/meteocore/commit/7f6f11b5205f83548a010b189304def4c39e0e5f))
* add GeoTIFF engine with directory polling for raster data ([87a8453](https://github.com/mrauhala/meteocore/commit/87a8453961d5a1e81c79cd86d98e1f89912cd575))
* add GRIB engine for NWP forecast data ([77ce672](https://github.com/mrauhala/meteocore/commit/77ce672afa9f9bfcda9ba4442b52a2f8d9c651bb))
* add GRIB engine for NWP forecast data ([d13f968](https://github.com/mrauhala/meteocore/commit/d13f96848b1f01a2a158016fe10cf81d627b6437)), closes [#53](https://github.com/mrauhala/meteocore/issues/53)
* add load shedding, response compression, and conditional requests ([9017e63](https://github.com/mrauhala/meteocore/commit/9017e6319d34cf14d2fda584d8c300c3aeab6534))
* add OGC API - Features as separate service alongside EDR ([6ba5fbd](https://github.com/mrauhala/meteocore/commit/6ba5fbd2afbcd4657d976b1576768d003565632e))
* add OGC API Tiles endpoint with TileMatrixSet support ([00914ef](https://github.com/mrauhala/meteocore/commit/00914ef002fc48ac17cc3a3eb54a83afa970b0f0))
* add OpenAPI definitions and Swagger UI for EDR, Features, and Maps APIs ([8b7fa24](https://github.com/mrauhala/meteocore/commit/8b7fa24b0b7f56eb05cb25d4b6635be884e3ff60))
* add separate S3 config and dynamic date-based prefix pattern ([9107c66](https://github.com/mrauhala/meteocore/commit/9107c66f8894fbca03db0fbcc59457eabfaaee2c))
* add structured request logging middleware ([d2f3c51](https://github.com/mrauhala/meteocore/commit/d2f3c5111a52ca7354bfa30137e5d62bfd8865f3))
* add structured request logging middleware ([d1dd93a](https://github.com/mrauhala/meteocore/commit/d1dd93a4b652b5d538974858db25d306ac68a1b3))
* add temporal_start/temporal_end to health endpoint ([cc9108a](https://github.com/mrauhala/meteocore/commit/cc9108a3005f016dc8e48eff8ee25b9d2b371967))
* add WMS 1.3.0 support with COG overview rendering ([9d7384f](https://github.com/mrauhala/meteocore/commit/9d7384fe0a1696bb8e5cb82a35eb2d7ac5b2d212))
* **api-tiles:** MVT route via ?f=mvt content negotiation ([#127](https://github.com/mrauhala/meteocore/issues/127) Phase 2) ([bf9225b](https://github.com/mrauhala/meteocore/commit/bf9225b9441fe88f9e868cd61a13b95b478c6932))
* **api-tiles:** MVT route via ?f=mvt content negotiation ([#127](https://github.com/mrauhala/meteocore/issues/127) Phase 2) ([cb1133f](https://github.com/mrauhala/meteocore/commit/cb1133f69f1aa9790264d2da9c98506658f8bbaa))
* **config:** support collections_dir for per-file collection configs ([8acf5c7](https://github.com/mrauhala/meteocore/commit/8acf5c723be9560f667d2fea32d32b8b78e07ab3)), closes [#87](https://github.com/mrauhala/meteocore/issues/87)
* EDR area query with exact polygon clipping ([fb88d85](https://github.com/mrauhala/meteocore/commit/fb88d8566f91f07181e8283c209ec55e1aebce02))
* EDR-style temporal extent in health endpoint ([087a8fb](https://github.com/mrauhala/meteocore/commit/087a8fb3daf9a55532659ef5dbb9676b95b11f25))
* **engine-grib:** NOAA GFS support with source-unit-driven labels ([e01d2a2](https://github.com/mrauhala/meteocore/commit/e01d2a2f63b79b03be542878b2a89157b84bcf95))
* **engine-grib:** NOAA GFS support with source-unit-driven labels ([f938902](https://github.com/mrauhala/meteocore/commit/f9389028ca3392f721ff2184821634eb6d942cdc))
* GRIB rendering, health, and polling improvements ([41c83ee](https://github.com/mrauhala/meteocore/commit/41c83eea48954e0b0ee9efe3051679a92076deb9))
* initial metocean data server with OGC EDR API ([9db2883](https://github.com/mrauhala/meteocore/commit/9db2883f8057a9d8c14552455f4e7fff8f43c713))
* JSON logging and X-Request-ID correlation ([b4e040f](https://github.com/mrauhala/meteocore/commit/b4e040f1ead5c04aba9d28ef16af4ae4a159c176))
* JSON logging and X-Request-ID correlation ([a0b4c9e](https://github.com/mrauhala/meteocore/commit/a0b4c9e1cf7ccdb7cbda0271f50724bbf895638e))
* OGC API Maps Phase 3 — api-maps crate with JSON endpoints ([868ee2d](https://github.com/mrauhala/meteocore/commit/868ee2dfcc335f7c652ed0e0fe0da89eda252fb7))
* per-collection cache metrics and utilization gauges ([61edf05](https://github.com/mrauhala/meteocore/commit/61edf057e33eb3a23ea08e95264c05aef0ed797a))
* per-collection cache metrics and utilization gauges ([204fd4f](https://github.com/mrauhala/meteocore/commit/204fd4fde535c4e5f30495042ac8b3f4cc37db38))
* per-parameter default colormaps and precipitation_rate colormap ([5f6b4c9](https://github.com/mrauhala/meteocore/commit/5f6b4c92df3be3ce77b20a9cb711b79b5a592bb4))
* **preview:** embedded MapLibre SPA at /preview ([#126](https://github.com/mrauhala/meteocore/issues/126) Phase 2) ([#133](https://github.com/mrauhala/meteocore/issues/133)) ([a24a64b](https://github.com/mrauhala/meteocore/commit/a24a64bf97f9ce55980808343abdeddf9b842327))
* **preview:** manifest.json — unified discovery for the UI ([#126](https://github.com/mrauhala/meteocore/issues/126) Phase 1) ([#132](https://github.com/mrauhala/meteocore/issues/132)) ([ada14fe](https://github.com/mrauhala/meteocore/commit/ada14fe230b23c651428f568f4f200bcfbf23112))
* **preview:** raster layer rendering + style picker ([#126](https://github.com/mrauhala/meteocore/issues/126) Phase 3) ([#134](https://github.com/mrauhala/meteocore/issues/134)) ([3da360b](https://github.com/mrauhala/meteocore/commit/3da360be450d350373b2293e461203d232bef81f))
* **preview:** time slider + polished cards + opt-in layers ([#126](https://github.com/mrauhala/meteocore/issues/126) Phase 5) ([#137](https://github.com/mrauhala/meteocore/issues/137)) ([071e439](https://github.com/mrauhala/meteocore/commit/071e43908a05092a923ed78e35f9be095dd941f0))
* **preview:** vector tile layers + click popups ([#126](https://github.com/mrauhala/meteocore/issues/126) Phase 4) ([#135](https://github.com/mrauhala/meteocore/issues/135)) ([b39ddd5](https://github.com/mrauhala/meteocore/commit/b39ddd5d3035000bf18808503dab50f664743073))
* security hardening — admin auth, metrics fix, config validation, CORS ([aaa9e68](https://github.com/mrauhala/meteocore/commit/aaa9e6881b7c61a3cab829dfb5a81b348628708e))
* **server:** log error reason on 4xx/5xx responses ([e9b4520](https://github.com/mrauhala/meteocore/commit/e9b452028001240b4cf439e6b6cc62d1ff47fc04))
* **server:** wire engine-postgis into load/reload path ([#109](https://github.com/mrauhala/meteocore/issues/109)) ([9dd256b](https://github.com/mrauhala/meteocore/commit/9dd256bc38387edede6aa7a75a448a8e558cbbe1))
* style-to-parameter mapping for multi-parameter WMS rendering ([346dbe3](https://github.com/mrauhala/meteocore/commit/346dbe3552acb76d4c4e4b0e63073ee3cff71624))
* support collections_dir for per-file collection configs ([c3efaa5](https://github.com/mrauhala/meteocore/commit/c3efaa55558f770331e723c54b602042cdc40ca8))
* tier 3 robustness — backoff, poison recovery, COG logging, staleness ([939b0d0](https://github.com/mrauhala/meteocore/commit/939b0d063e2441608ef0a11b70b51cb120bb4120))
* wire querydata engine into server with poll loops ([c63000b](https://github.com/mrauhala/meteocore/commit/c63000b370b50c667ec77b5783f5e651c81665cf))
* WMS Phase 2 — styles, JPEG, legends, new colormaps ([03ddd4b](https://github.com/mrauhala/meteocore/commit/03ddd4bd1795a20cebc04976254b32b551f21b02))
* **wms:** add shared style bundles referenced by collections ([aaa0c93](https://github.com/mrauhala/meteocore/commit/aaa0c9321c019d82a9803a90839514a33ddaaefd)), closes [#95](https://github.com/mrauhala/meteocore/issues/95)


### Bug Fixes

* address PR review feedback ([845e1f3](https://github.com/mrauhala/meteocore/commit/845e1f30e6e2965ff99abbf59c611b2006ed270b))
* address review findings (perf, architecture, validation) ([46be06c](https://github.com/mrauhala/meteocore/commit/46be06c85146ac29a9e8bba8826abb59fdf64775))
* address review findings from comprehensive codebase review ([a8041ab](https://github.com/mrauhala/meteocore/commit/a8041ab27b1538551bf6443a3cdfb23bb7469262))
* cargo fmt formatting in main.rs ([ddb0390](https://github.com/mrauhala/meteocore/commit/ddb039041357c0a19fd4c9e35bbcfc5c933da433))
* **ci:** revert workspace.package inheritance for release-please ([#140](https://github.com/mrauhala/meteocore/issues/140)) ([165805e](https://github.com/mrauhala/meteocore/commit/165805e84de0a821419af5f1168d935ec7af36cf))
* **config:** reject duplicate extra names; resolve bundle once per collection ([25796c0](https://github.com/mrauhala/meteocore/commit/25796c0593de1d94f9bd4d7928d8334c5c4a45b3))
* critical review items — safety, shutdown, observability ([d401ad0](https://github.com/mrauhala/meteocore/commit/d401ad009e4f361acf7026ca3fe99d5ac18fb72a))
* **engine-postgis:** PR review round 3 ([93f4961](https://github.com/mrauhala/meteocore/commit/93f49615396f4bf7f22362c17319fb7b34f94ba7))
* graceful degradation on collection load failures ([b2fcf38](https://github.com/mrauhala/meteocore/commit/b2fcf38afc5d9bca5df8082290f4a20de8bd223b))
* move CORS layer to outermost position so all routes get headers ([7875351](https://github.com/mrauhala/meteocore/commit/78753513b3d26317a4e65d2269a863066e2a8a07))
* only return 503 when all collections have failed ([7011113](https://github.com/mrauhala/meteocore/commit/7011113e7b6b481db20f1ea897b86469c9d3ade4))
* only return 503 when all collections have failed ([3086b2b](https://github.com/mrauhala/meteocore/commit/3086b2bf03d6bed90e78940f2dc0f56f2bfe41a0))
* populate http_response_bytes_total from body size hint ([4b55795](https://github.com/mrauhala/meteocore/commit/4b557958a9e004fba6a79e23e73db22b444f00d0))
* populate http_response_bytes_total from body size hint ([974f264](https://github.com/mrauhala/meteocore/commit/974f2649496b0669c2c62348805691e76da21639))
* **pr-117:** address review feedback ([f0de6f1](https://github.com/mrauhala/meteocore/commit/f0de6f1870bf106b3d1feabab8983d87bb75d994))
* **pr-117:** redact WMS internal errors, dedupe log arms ([a78c50e](https://github.com/mrauhala/meteocore/commit/a78c50ea16947053555bc7b07e31f048319265c3))
* use shared rayon pool and serialize reload requests ([81291e5](https://github.com/mrauhala/meteocore/commit/81291e59c3c4cac64dccf6384027bd0db0c72e85))
* WMS trailing slash routing and landing page link ([0f47063](https://github.com/mrauhala/meteocore/commit/0f4706363b5283a8de43cf74eb91cd05ede9ec74))
* **wms:** block style_bundles in per-collection files; document incompatibilities ([7e23614](https://github.com/mrauhala/meteocore/commit/7e236149a02c7be044899d4c72c3ef01bd2910e6))
* **wms:** reject empty parameter on extras; warn on unresolved bundle ref ([6b19424](https://github.com/mrauhala/meteocore/commit/6b19424bafb7791d485bb007cee67447e549ed44))
* **wms:** scope bundle extras by parameter; cover resolve_bundle fallback ([158a31b](https://github.com/mrauhala/meteocore/commit/158a31b346f0aaa0ecf32d3b9299410ffa575660))


### Performance Improvements

* **render:** bump shared render semaphore to 2× cores (min 8) ([#148](https://github.com/mrauhala/meteocore/issues/148)) ([f6377e4](https://github.com/mrauhala/meteocore/commit/f6377e467d6f18504413b551201f4968917c5330))
