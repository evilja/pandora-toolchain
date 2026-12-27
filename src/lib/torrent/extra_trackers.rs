use std::collections::HashSet;

use reqwest::Url;

use super::error::{Result, TorrentError};

// Public trackers that made the local qBittorrent download find peers. pnp2p appends them to
// public torrents and magnets; a private torrent keeps only the trackers it already carries.
const DEFAULT_EXTRA_TRACKERS: &[&str] = &[
    "udp://open.stealth.si:80/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.cyberia.is:6969/announce",
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker.birkenwald.de:6969/announce",
    "udp://tracker.moeking.me:6969/announce",
    "udp://ipv4.tracker.harry.lu:80/announce",
    "udp://odd-hd.fr:6969/announce",
    "udp://tracker.srv00.com:6969/announce",
    "udp://d40969.acod.regrucolo.ru:6969/announce",
    "udp://z.mercax.com:53/announce",
    "http://tracker.openbittorrent.com:80/announce",
    "udp://opentracker.i2p.rocks:6969/announce",
    "udp://tracker.internetwarriors.net:1337/announce",
    "udp://tracker.leechers-paradise.org:6969/announce",
    "udp://coppersurfer.tk:6969/announce",
    "udp://tracker.zer0day.to:1337/announce",
    "http://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://open.tracker.cl:1337/announce",
    "http://open.tracker.cl:1337/announce",
    "udp://tracker.qu.ax:6969/announce",
    "http://tracker.qu.ax:6969/announce",
    "udp://tracker.theoks.net:6969/announce",
    "udp://tracker-udp.gbitt.info:80/announce",
    "udp://tracker.startwork.cv:1337/announce",
    "udp://tracker.bittor.pw:1337/announce",
    "udp://tracker.corpscorp.online:80/announce",
    "udp://tracker2.dler.org:80/announce",
    "udp://tracker.dler.org:6969/announce",
    "http://tracker2.dler.org:80/announce",
    "http://tracker.dler.org:6969/announce",
    "http://tracker.dler.com:6969/announce",
    "udp://tracker.t-rb.org:6969/announce",
    "udp://tracker.ixuexi.click:6969/announce",
    "udp://tracker.edkj.club:6969/announce",
    "https://tracker.aburaya.live:443/announce",
    "https://track3r.site:443/announce",
    "https://t1.hloli.org:443/announce",
    "http://tracker.edkj.club:6969/announce",
    "udp://tracker.tryhackx.org:6969/announce",
    "udp://tracker.peerfect.org:6969/announce",
    "udp://tracker.opentrackr.com:6969/announce",
    "udp://tracker.ilibr.org:6969/announce",
    "udp://mail.segso.net:6969/announce",
    "udp://tracker.ducks.party:1984/announce",
    "http://tracker.renfei.net:8080/announce",
    "udp://tracker.nyaa.vc:6969/announce",
    "udp://tracker.gmi.gd:6969/announce",
    "udp://t.overflow.biz:6969/announce",
    "udp://bittorrent-tracker.e-n-c-r-y-p-t.net:1337/announce",
    "https://tracker.pmman.tech:443/announce",
    "https://ht.therarbg.to:443/announce",
    "http://t.overflow.biz:6969/announce",
    "udp://retracker01-msk-virt.corbina.net:80/announce",
    "udp://evan.im:6969/announce",
    "udp://tracker.wildkat.net:6969/announce",
    "udp://tracker.filemail.com:6969/announce",
    "udp://tr4ck3r.duckdns.org:6969/announce",
    "https://tracker.nekomi.cn:443/announce",
    "https://004430.xyz:443/announce",
    "http://tracker.mywaifu.best:6969/announce",
    "http://004430.xyz:80/announce",
    "udp://tracker.skynetcloud.site:6969/announce",
    "udp://tracker.bluefrog.pw:2710/announce",
    "udp://seedpeer.net:6969/announce",
    "udp://open.ftorrent.com:443/announce",
    "udp://ns575949.ip-51-222-82.net:6969/announce",
    "udp://martin-gebhardt.eu:25/announce",
    "https://tracker.gcrenwp.top:443/announce",
    "https://tracker.7471.top:443/announce",
    "http://tracker.bittor.pw:1337/announce",
    "udp://tracker.fnix.net:6969/announce",
    "udp://tr.btube3.com:2010/announce",
    "udp://admin.52ywp.com:6969/announce",
    "https://tracker.zhuqiy.com:443/announce",
    "http://tracker.23794.top:6969/announce",
    "udp://tracker.torrents.observer:80/announce",
    "udp://tracker.okade.pro:1337/announce",
    "udp://tracker.nyaa.net:6969/announce",
    "udp://tracker.kagami.blog:810/announce",
    "udp://tracker.evergarden.uk:1914/announce",
    "udp://tracker.cn.nyaa.net:6969/announce",
    "udp://tracker.bunk.im:6969/announce",
    "udp://opentracker.lain.moscow:6969/announce",
    "udp://kolankoalastree.newtrackon.co.nz:1337/announce",
    "udp://archive.torrentonline.cc:42069/announce",
    "https://tracker.foreverpirates.co:443/announce",
    "https://tr.nyacat.pw:443/announce",
    "https://open.ftorrent.com:443/announce",
    "https://edgev.duckdns.org:443/announce",
    "http://tracker.zhuqiy.dgj055.icu:80/announce",
    "http://tracker.okade.pro:1337/announce",
    "http://tr.nyacat.pw:80/announce",
    "http://tr.highstar.shop:80/announce",
    "http://opentracker.lain.moscow:6969/announce",
    "udp://whybother.torrentonline.cc:42069/announce",
    "udp://tracker.playground.ru:6969/announce",
    "udp://t2.itrus.su:1212/announce",
    "udp://t1.itrus.su:1212/announce",
    "udp://ipv4announce.sktorrent.eu:6969/announce",
    "https://t.213891.xyz:443/announce",
    "http://1337.abcvg.info:80/announce",
];

pub fn default_extra_trackers() -> Vec<String> {
    DEFAULT_EXTRA_TRACKERS
        .iter()
        .map(|tracker| (*tracker).to_string())
        .collect()
}

// from_env is the production path, so the built-in list is on unless the operator replaces or
// disables it. ClientConfig::default stays empty so unit tests do not announce to the public swarm.
pub fn load_extra_trackers() -> Result<Vec<String>> {
    if let Ok(path) = std::env::var("PNP2P_EXTRA_TRACKERS_FILE") {
        let path = path.trim();
        if !path.is_empty() {
            let text = std::fs::read_to_string(path).map_err(|error| {
                TorrentError::metainfo(format!(
                    "PNP2P_EXTRA_TRACKERS_FILE could not be read: {error}"
                ))
            })?;
            return Ok(parse_tracker_list(&text));
        }
    }
    let Ok(value) = std::env::var("PNP2P_EXTRA_TRACKERS") else {
        return Ok(default_extra_trackers());
    };
    let trimmed = value.trim();
    if trimmed.is_empty()
        || matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    {
        return Ok(Vec::new());
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "yes" | "default"
    ) {
        return Ok(default_extra_trackers());
    }
    Ok(parse_tracker_list(trimmed))
}

pub fn parse_tracker_list(text: &str) -> Vec<String> {
    let mut trackers = Vec::new();
    let mut seen = HashSet::new();
    for raw in text.split(|ch: char| ch == ',' || ch.is_whitespace()) {
        let tracker = raw.trim();
        if tracker.is_empty() || !usable_tracker(tracker) || !seen.insert(tracker.to_string()) {
            continue;
        }
        trackers.push(tracker.to_string());
    }
    trackers
}

pub fn append_extra_trackers(trackers: &mut Vec<String>, extras: &[String], private: bool) {
    if private || extras.is_empty() {
        return;
    }
    let mut seen: HashSet<String> = trackers.iter().cloned().collect();
    for tracker in extras {
        if usable_tracker(tracker) && seen.insert(tracker.clone()) {
            trackers.push(tracker.clone());
        }
    }
}

fn usable_tracker(tracker: &str) -> bool {
    Url::parse(tracker)
        .ok()
        .is_some_and(|url| matches!(url.scheme(), "http" | "https" | "udp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_list_is_the_public_set_that_was_saved_for_qbittorrent() {
        let trackers = default_extra_trackers();
        assert_eq!(trackers.len(), 105);
        assert_eq!(
            trackers.first().map(String::as_str),
            Some("udp://open.stealth.si:80/announce")
        );
        assert_eq!(
            trackers.last().map(String::as_str),
            Some("http://1337.abcvg.info:80/announce")
        );
        assert_eq!(parse_tracker_list(&trackers.join("\n")).len(), 105);
    }

    #[test]
    fn extra_trackers_are_appended_once_and_skipped_for_private_torrents() {
        let mut public = vec!["http://tracker.invalid/announce".to_string()];
        append_extra_trackers(
            &mut public,
            &[
                "http://tracker.invalid/announce".to_string(),
                "udp://open.stealth.si:80/announce".to_string(),
                "wss://tracker.invalid/announce".to_string(),
            ],
            false,
        );
        assert_eq!(
            public,
            vec![
                "http://tracker.invalid/announce".to_string(),
                "udp://open.stealth.si:80/announce".to_string(),
            ]
        );

        let mut private = vec!["http://tracker.invalid/announce".to_string()];
        append_extra_trackers(
            &mut private,
            &["udp://open.stealth.si:80/announce".to_string()],
            true,
        );
        assert_eq!(private, vec!["http://tracker.invalid/announce".to_string()]);
    }
}
