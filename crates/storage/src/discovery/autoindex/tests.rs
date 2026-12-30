use std::sync::Arc;

use super::super::{ProbedFile, Schedule, TemplateParameter, TemplateSpec, TimeWindow};
use super::*;
use crate::test_store::MetaStore;

const MSC: [(&str, &str); 3] = [
    (
        "000",
        include_str!("../../../../../testdata/http-listings/msc-gdps-20261230T00Z-000.html"),
    ),
    (
        "168",
        include_str!("../../../../../testdata/http-listings/msc-gdps-20261230T00Z-168.html"),
    ),
    (
        "171",
        include_str!("../../../../../testdata/http-listings/msc-gdps-20261230T00Z-171.html"),
    ),
];
const DWD: &str =
    include_str!("../../../../../testdata/http-listings/dwd-icon-t_2m-20261230T00Z.html");

/// The day the pages were fetched, hours after the run was uploaded.
const NOW: &str = "2026-12-30T07:30:00Z";
const T2: &str = "AirTemp_AGL-2m";
const T400: &str = "AirTemp_IsbL-0400";
const PSL: &str = "Pressure_MSL";

fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn msc_dir(lead: &str) -> String {
    format!("20261230/WXO-DD/model_gdps/15km/00/{lead}")
}

fn msc_key(token: &str, lead: &str) -> String {
    let dir = msc_dir(lead);
    format!("{dir}/20261230T00Z_MSC_GDPS_{token}_LatLon0.15_PT{lead}H.grib2")
}

fn msc_spec() -> TemplateSpec {
    let parameter = |token: &str| TemplateParameter {
        token: token.into(),
        leads: vec![0, 168, 171],
    };
    TemplateSpec {
        parameters: [T2, T400, PSL].map(parameter).to_vec(),
        prefix_pattern: "%Y%m%d/WXO-DD/model_gdps/15km/{run}/{lead:3}".into(),
        time_window: Some(TimeWindow::parse("PT12H").unwrap()),
        run_grace: Duration::hours(2),
        ..TemplateSpec::new(
            "",
            "%Y%m%dT{run}Z_MSC_GDPS_{parameter}_LatLon0.15_PT{lead:3}H.grib2",
            Schedule::Runs { run_hours: vec![0] },
            "gdps",
        )
    }
}

/// The server's pages, and a HEAD of each file they list, in between the
/// sizes its page allows and in its minute; the sentinel's as answered.
fn msc() -> (Arc<MetaStore>, DataStore) {
    let meta = Arc::new(MetaStore::default());
    for (lead, page) in MSC {
        let dir = msc_dir(lead);
        for (name, entry) in parse(page.as_bytes()).unwrap() {
            let modified = entry.modified.and_utc() + Duration::seconds(37);
            let size = entry.size.0.midpoint(entry.size.1);
            meta.set(&[dir.as_str(), &name].join("/"), size, Some(modified));
        }
        meta.put_body(&dir, page);
    }
    let uploaded = Some(at("2026-12-30T03:53:37Z"));
    meta.set(&msc_key(T2, "000"), 1_335_787, uploaded);
    (meta.clone(), DataStore::new(meta))
}

fn of<'a>(files: &'a [ProbedFile], key: &str) -> &'a ObjectVersion {
    &files.iter().find(|file| file.key == key).unwrap().version
}

/// Apache's page: names, minutes, and sizes as the range they were rounded
/// from, which holds what a HEAD answered; a small size is exact.
#[test]
fn an_apache_page_is_read() {
    let page = parse(MSC[0].1.as_bytes()).unwrap();
    assert_eq!(page.len(), 6, "not the sort links or the parent: {page:?}");
    let entry = |token: &str, lead: usize| {
        let key = msc_key(token, MSC[lead].0);
        parse(MSC[lead].1.as_bytes()).unwrap()[key.rsplit('/').next().unwrap()]
    };
    for (token, lead, size) in [
        (T2, 0, 1_335_787),
        (T400, 1, 947_340),
        (T2, 2, 1_295_581),
        (PSL, 2, 731_125),
    ] {
        let (least, most) = entry(token, lead).size;
        assert!(least < size && size < most, "{token}: {least} to {most}");
        assert!(most - least < size / 4, "{token}: {least} to {most}");
    }
    let accumulation = entry("ConvectivePrecip-Accum_Sfc", 0);
    assert_eq!(accumulation.size, (205, 205));
    assert_eq!(accumulation.modified.to_string(), "2026-12-30 03:53:00");
}

/// nginx's page: seconds and exact sizes.
#[test]
fn an_nginx_page_is_read() {
    let page = parse(DWD.as_bytes()).unwrap();
    assert_eq!(page.len(), 13);
    let first = page["PT000H00M.grib2"];
    assert_eq!(first.size, (3_330_753, 3_330_753));
    assert_eq!(first.modified.to_string(), "2026-12-30 02:36:34");
}

/// A page is untrusted: only plain names of the directory itself count,
/// with a time and a size after them, and only on a page that says it is
/// an index.
#[test]
fn only_names_in_the_directory_are_taken() {
    let page = r#"<html><head><title>Index of /x</title></head><table>
        <tr><td><a href="a%20b&amp;c.grib2">x</a></td><td>2026-Dec-30 02:36:34</td><td>3.1M</td></tr>
        <tr><td><a class="f" HREF="./d.grib2">x</a></td><td>30-Dec-2026 02:36</td><td>12</td></tr>
        <tr><td><a href="../up.grib2">x</a></td><td>30-Dec-2026 02:36</td><td>12</td></tr>
        <tr><td><a href="https://elsewhere.example/e.grib2">x</a></td><td>30-Dec-2026 02:36</td><td>12</td></tr>
        <tr><td><a href="..%2Fup.grib2">x</a></td><td>30-Dec-2026 02:36</td><td>12</td></tr>
        <tr><td><a href=".hidden.grib2">x</a></td><td>30-Dec-2026 02:36</td><td>12</td></tr>
        <tr><td><a href="f.grib2.tmp">x</a></td><td>30-Dec-2026 02:36</td><td>12</td></tr>
        <tr><td><a href="sub/">x</a></td><td>30-Dec-2026 02:36</td><td>-</td></tr>
        <tr><td><a href="no-size.grib2">x</a></td><td>30-Dec-2026 02:36</td><td>-</td></tr>
        <tr><td><a href="bad-date.grib2">x</a></td><td>99-Dec-2026 02:36</td><td>12</td></tr>
        <tr><td><a href="huge.grib2">x</a></td><td>30-Dec-2026 02:36</td><td>99999999999999999999</td></tr>
        </table></html>"#;
    let mut names: Vec<_> = parse(page.as_bytes()).unwrap().into_keys().collect();
    names.sort();
    assert_eq!(names, ["a b&c.grib2", "d.grib2"]);
    let other = page.replace("Index of", "Welcome to");
    assert_eq!(parse(other.as_bytes()), None);
    assert_eq!(parse(b"\xff\xfe<a href="), None);
}

/// A run in three directories costs three pages, and one HEAD a poll. The
/// file the producer never publishes is not looked for by name, sizes are
/// upper bounds, and what is known stays as it is while the pages agree.
#[tokio::test(flavor = "multi_thread")]
async fn pages_answer_for_every_file_of_a_directory() {
    let (meta, store) = msc();
    let mut prober = TemplateProber::new(msc_spec()).unwrap();
    let mut listings = Listings::new("gdps");
    let report = listings.poll(&mut prober, &store, at(NOW)).unwrap();
    assert_eq!((report.catalogs, report.heads), (1, 1));
    let report = listings.poll(&mut prober, &store, at(NOW)).unwrap();
    assert_eq!((report.catalogs, report.heads, report.checked), (3, 1, 8));
    assert_eq!(report.published, [at("2026-12-30T00:00:00Z")]);
    assert_eq!(prober.files().len(), 8, "all but {T400} at 171 h");
    assert!(listings.sizes_are_bounds());
    let files = prober.files();
    let pressure = of(&files, &msc_key(PSL, "171"));
    assert!((731_125..=740_000).contains(&pressure.size), "{pressure:?}");
    assert_eq!(pressure.last_modified, Some(at("2026-12-30T04:48:00Z")));
    let headed = meta.take_headed();
    assert!(!headed.contains(&msc_key(T400, "171")), "{headed:?}");

    // The recheck of a published run changes nothing.
    let later = at(NOW) + super::super::SETTLED_RECHECK;
    let report = listings.poll(&mut prober, &store, later).unwrap();
    assert!(report.catalogs > 0 && !report.changed(), "{report:?}");
    // A HEAD of a listed file, should the listing go, does not either.
    meta.put_body(&msc_dir("000"), "<html>maintenance</html>");
    let later = later + super::super::SETTLED_RECHECK;
    let report = listings.poll(&mut prober, &store, later).unwrap();
    assert!(report.heads > 0 && !report.changed(), "{report:?}");
}

/// Times in the server's own zone are moved to UTC by the file HEADed: a
/// file written a minute ago is not hours old.
#[tokio::test(flavor = "multi_thread")]
async fn local_times_are_told_by_a_head() {
    let (meta, store) = msc();
    let page = MSC[0].1.replace("2026-12-30 03:53", "2026-12-29 22:53");
    meta.put_body(&msc_dir("000"), page);
    let spec = TemplateSpec {
        parameters: vec![TemplateParameter {
            token: T2.into(),
            leads: vec![0],
        }],
        ..msc_spec()
    };
    let mut prober = TemplateProber::new(spec).unwrap();
    let mut listings = Listings::new("gdps");
    let minute_later = at("2026-12-30T03:55:00Z");
    listings.poll(&mut prober, &store, minute_later).unwrap();
    assert!(prober.files().is_empty(), "too new to be whole");
    listings.poll(&mut prober, &store, at(NOW)).unwrap();
    let modified = prober.files()[0].version.last_modified;
    assert_eq!(modified, Some(at("2026-12-30T03:53:00Z")));
}

/// A server without listings, however it says so, has its files looked up
/// one by one, and its directories are not asked for again. So has one
/// whose page is of other files than it serves.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_listings_has_its_files_headed() {
    let page = |body: &str| (msc_dir("000"), body.to_string());
    let stale = MSC[0].1.replace("1.3M", "9.9M");
    let lacking = MSC[0].1.replace(T2, "Other");
    for (page, forbidden) in [
        (None, false),
        (None, true),
        (Some(page("<html>Welcome</html>")), false),
        (Some(page(&stale)), false),
        (Some(page(&lacking)), false),
    ] {
        let meta = Arc::new(MetaStore::default());
        let uploaded = Some(at("2026-12-30T03:53:37Z"));
        for token in [T2, T400, PSL] {
            for lead in ["000", "168", "171"] {
                meta.set(&msc_key(token, lead), 1_335_787, uploaded);
            }
        }
        if let Some((dir, body)) = &page {
            meta.put_body(dir, body.clone());
        }
        if forbidden {
            meta.forbidden.lock().unwrap().insert(msc_dir("000"));
        }
        let store = DataStore::new(meta.clone());
        let mut prober = TemplateProber::new(msc_spec()).unwrap();
        let mut listings = Listings::new("gdps");
        listings.poll(&mut prober, &store, at(NOW)).unwrap();
        meta.take_fetched();
        let report = listings.poll(&mut prober, &store, at(NOW)).unwrap();
        assert_eq!(report.published.len(), 1, "{page:?} {report:?}");
        assert_eq!((report.catalogs, report.heads), (0, 8));
        assert_eq!(prober.files()[0].version.size, 1_335_787);
        assert!(meta.take_fetched().is_empty());
        assert!(!listings.sizes_are_bounds());
    }
}

/// A run not out yet: its missing directory is no sign of a server without
/// listings.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_directory_is_a_run_not_out_yet() {
    let (_, store) = msc();
    let mut prober = TemplateProber::new(msc_spec()).unwrap();
    let mut listings = Listings::new("gdps");
    let nothing = DataStore::new(Arc::new(MetaStore::default()));
    let report = listings.poll(&mut prober, &nothing, at(NOW)).unwrap();
    assert_eq!((report.failed, report.heads), (0, 1));
    listings.poll(&mut prober, &store, at(NOW)).unwrap();
    let report = listings.poll(&mut prober, &store, at(NOW)).unwrap();
    assert_eq!((report.catalogs, report.heads), (3, 1));
    // Seen to appear, it has its whole grace from now.
    assert_eq!(prober.waiting()[0].settled, 8);
}

/// A page that cannot be fetched leaves its files as they were, and is no
/// reason to HEAD each of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_page_fails_its_files_only() {
    let (meta, store) = msc();
    let mut prober = TemplateProber::new(msc_spec()).unwrap();
    let mut listings = Listings::new("gdps");
    listings.poll(&mut prober, &store, at(NOW)).unwrap();
    meta.failing.lock().unwrap().insert(msc_dir("168"));
    let report = listings.poll(&mut prober, &store, at(NOW)).unwrap();
    assert_eq!((report.catalogs_failed, report.failed), (1, 0));
    assert_eq!(report.heads, 1);
    assert!(prober.files().is_empty(), "the run waits for an answer");
    assert_eq!(prober.waiting()[0].failed, 3);
    meta.failing.lock().unwrap().clear();
    listings.poll(&mut prober, &store, at(NOW)).unwrap();
    assert_eq!(prober.files().len(), 8);

    // Nothing at all answers.
    let mut prober = TemplateProber::new(msc_spec()).unwrap();
    let mut listings = Listings::new("gdps");
    meta.failing.lock().unwrap().insert(msc_dir("000"));
    let report = listings.poll(&mut prober, &store, at(NOW)).unwrap();
    assert!(report.unreachable(), "{report:?}");
}

/// A page is fetched under the background budget (#1011): a stalled body is
/// waited for, past the 30 s a request would.
#[test]
fn a_stalled_page_outlasts_the_request_budget() {
    use crate::test_util::{run_stalled, StalledBody};

    let dir = msc_dir("171");
    let stalled = StalledBody::with_objects([(dir.as_str(), MSC[2].1.as_bytes())]);
    let store = DataStore::new(stalled.clone());
    let keys = [ObjectPath::from(msc_key(T2, "171"))];
    let failed = run_stalled(&stalled, move || {
        let mut asked = Asked::default();
        let mut listings = Listings::new("gdps");
        let answers = listings.lookup(&store, &keys, &[None], &mut asked);
        let _ = answers.unwrap();
        asked.pages_failed
    });
    assert_eq!(failed, 0);
}

/// Files announced (#1765) and files listed are the same files. A run told
/// of file by file is served without a page being read; one whose
/// announcement was lost is found on its directory's page; and the pages
/// change nothing about the others until one is replaced.
#[tokio::test(flavor = "multi_thread")]
async fn announced_files_agree_with_the_pages() {
    let (meta, store) = msc();
    let parameter = |token: &str| TemplateParameter {
        token: token.into(),
        leads: vec![0, 168, 171],
    };
    let spec = TemplateSpec {
        parameters: [T2, PSL].map(parameter).to_vec(),
        ..msc_spec()
    };
    let mut prober = TemplateProber::new(spec).unwrap();
    let mut listings = Listings::new("gdps");
    prober.set_listening(true);
    let nothing = DataStore::new(Arc::new(MetaStore::default()));
    listings.poll(&mut prober, &nothing, at(NOW)).unwrap();

    let lost = msc_key(PSL, "168");
    for lead in ["000", "168", "171"] {
        for token in [T2, PSL] {
            let key = msc_key(token, lead);
            if key != lost {
                let key = ObjectPath::from(key);
                let size = store.head(&key).unwrap().size;
                prober.announce(&key, Some(size), at(NOW));
            }
        }
    }
    prober.publish_announced(at(NOW));
    assert_eq!(prober.whole_leads().len(), 4, "0 and 171 h");
    assert!(meta.take_fetched().is_empty());

    let report = listings.poll(&mut prober, &store, at(NOW)).unwrap();
    assert_eq!((report.catalogs, report.checked), (1, 1));
    assert_eq!(report.published.len(), 1);
    assert!(listings.sizes_are_bounds());
    let files = prober.files();
    assert_eq!(files.len(), 6);
    let sentinel = of(&files, &msc_key(T2, "000"));
    assert_eq!(*sentinel, ObjectVersion::sized(1_335_787));

    let later = at(NOW) + super::super::SETTLED_RECHECK;
    let report = listings.poll(&mut prober, &store, later).unwrap();
    assert!(report.catalogs > 0 && !report.changed(), "{report:?}");
    let files = prober.files();
    let sentinel = of(&files, &msc_key(T2, "000"));
    assert_eq!(sentinel.size, 1_335_787);
    assert_eq!(sentinel.last_modified, Some(at("2026-12-30T03:53:00Z")));

    // Written again at the same size.
    let page = MSC[0].1.replace("2026-12-30 03:53", "2026-12-30 07:45");
    meta.put_body(&msc_dir("000"), page);
    let written = Some(at("2026-12-30T07:45:37Z"));
    meta.set(&msc_key(T2, "000"), 1_335_787, written);
    let later = later + super::super::SETTLED_RECHECK;
    let report = listings.poll(&mut prober, &store, later).unwrap();
    assert!(report.changed(), "{report:?}");
}
