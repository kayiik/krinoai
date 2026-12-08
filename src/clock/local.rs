//! Read-only OS timezone access; no process-global offset cache or timezone mutation.
use super::LocalZone;
use crate::util::{internal, Result};
use time::{Date, PrimitiveDateTime};

#[derive(Debug, Clone, Copy, Default)]
pub struct OsLocalZone;

#[cfg(not(windows))]
impl LocalZone for OsLocalZone {
    fn local_at(&self, _: i64) -> Result<PrimitiveDateTime> {
        Err(unavailable())
    }
    fn resolve(&self, _: PrimitiveDateTime) -> Result<Vec<i64>> {
        Err(unavailable())
    }
    fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
        Err(unavailable())
    }
}

#[cfg(not(windows))]
fn unavailable() -> crate::util::Error {
    internal("Local timezone lookup is not supported on this platform; use timezone UTC or run the service on Windows")
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::clock::{civil_at, timestamp};
    use crate::util::sha256_hex;
    use time::Month;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTime,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTime,
        daylight_bias: i32,
    }

    #[repr(C)]
    struct DynamicZone {
        info: ZoneInformation,
        key: [u16; 128],
        dynamic_daylight_time_disabled: u8,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDynamicTimeZoneInformation(zone: *mut DynamicZone) -> u32;
        fn GetTimeZoneInformationForYear(
            year: u16,
            dynamic: *const DynamicZone,
            info: *mut ZoneInformation,
        ) -> i32;
        fn SystemTimeToTzSpecificLocalTimeEx(
            zone: *const DynamicZone,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
    }

    fn lookup_error(operation: &str) -> crate::util::Error {
        internal(format!("Local timezone {operation} failed: {}; check Windows timezone settings or choose timezone UTC",
            std::io::Error::last_os_error()))
    }

    fn supported_year(year: i32) -> Result<u16> {
        if !(1601..=9999).contains(&year) {
            return Err(internal("Windows local timezone lookup requires years 1601 through 9999; check the routine clock or choose timezone UTC"));
        }
        u16::try_from(year).map_err(|_| internal("Invalid Windows timezone year"))
    }

    fn dynamic_zone() -> Result<DynamicZone> {
        let mut zone = DynamicZone {
            info: ZoneInformation::default(),
            key: [0; 128],
            dynamic_daylight_time_disabled: 0,
        };
        // SAFETY: zone is a writable, correctly laid-out DYNAMIC_TIME_ZONE_INFORMATION.
        // The returned standard/daylight status is deliberately not part of the stamp.
        if unsafe { GetDynamicTimeZoneInformation(&mut zone) } == u32::MAX {
            return Err(lookup_error("zone lookup"));
        }
        Ok(zone)
    }

    fn yearly(zone: &DynamicZone, year: i32) -> Result<ZoneInformation> {
        let year = supported_year(year)?;
        let mut info = ZoneInformation::default();
        // SAFETY: both pointers are valid for the duration of this input/output call.
        if unsafe { GetTimeZoneInformationForYear(year, zone, &mut info) } == 0 {
            return Err(lookup_error("year-specific rule lookup"));
        }
        Ok(info)
    }

    fn system_time(dt: PrimitiveDateTime) -> Result<SystemTime> {
        Ok(SystemTime {
            year: supported_year(dt.year())?,
            month: u16::from(u8::from(dt.month())),
            day: u16::from(dt.day()),
            hour: u16::from(dt.hour()),
            minute: u16::from(dt.minute()),
            second: u16::from(dt.second()),
            milliseconds: dt.millisecond(),
            day_of_week: 0,
        })
    }

    fn from_system_time(dt: SystemTime) -> Result<PrimitiveDateTime> {
        let invalid = || {
            internal("Windows returned an invalid local timezone calendar value; check OS timezone settings")
        };
        let month = u8::try_from(dt.month).map_err(|_| invalid())?;
        let day = u8::try_from(dt.day).map_err(|_| invalid())?;
        let date = Date::from_calendar_date(
            i32::from(dt.year),
            Month::try_from(month).map_err(|_| invalid())?,
            day,
        )
        .map_err(|_| invalid())?;
        date.with_hms_milli(
            u8::try_from(dt.hour).map_err(|_| invalid())?,
            u8::try_from(dt.minute).map_err(|_| invalid())?,
            u8::try_from(dt.second).map_err(|_| invalid())?,
            dt.milliseconds,
        )
        .map_err(|_| invalid())
    }

    fn local_at(zone: &DynamicZone, utc_ms: i64) -> Result<PrimitiveDateTime> {
        let utc = system_time(civil_at(utc_ms)?)?;
        let mut local = SystemTime::default();
        // SAFETY: initialized input structs and a writable SYSTEMTIME output; the API
        // applies the captured dynamic zone's rules for the instant, not today's offset.
        if unsafe { SystemTimeToTzSpecificLocalTimeEx(zone, &utc, &mut local) } == 0 {
            return Err(lookup_error("UTC-to-local conversion"));
        }
        from_system_time(local)
    }

    fn rule_text(info: &ZoneInformation) -> String {
        format!(
            "{}:{}:{}:{:?}:{:?}",
            info.bias,
            info.standard_bias,
            info.daylight_bias,
            info.standard_date,
            info.daylight_date
        )
    }

    fn resolve_in(zone: &DynamicZone, local: PrimitiveDateTime) -> Result<Vec<i64>> {
        supported_year(local.year())?;
        let wall_ms = timestamp(local)?;
        let mut candidates = Vec::new();
        let min_utc = timestamp(Date::from_calendar_date(1601, Month::January, 1)
            .map_err(|e| internal(e.to_string()))?.midnight())?;
        let max_utc = timestamp(Date::MAX.with_hms_milli(23, 59, 59, 999)
            .map_err(|e| internal(e.to_string()))?)?;
        let mut representable = false;
        // Adjacent years cover rule/bias changes at the UTC/local year boundary.
        for year in (local.year() - 1).max(1601)..=(local.year() + 1).min(9999) {
            let info = yearly(zone, year)?;
            for seasonal_bias in [info.standard_bias, info.daylight_bias] {
                let bias = i64::from(info.bias) + i64::from(seasonal_bias);
                let utc_ms = wall_ms
                    .checked_add(
                        bias.checked_mul(60_000)
                            .ok_or_else(|| internal("Windows timezone bias overflow"))?,
                    )
                    .ok_or_else(|| internal("Windows timezone conversion overflow"))?;
                if !(min_utc..=max_utc).contains(&utc_ms) {
                    continue;
                }
                representable = true;
                if local_at(zone, utc_ms)? == local {
                    candidates.push(utc_ms);
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        if !representable {
            return Err(internal("No representable Windows timezone candidate in years 1601 through 9999; check the routine clock or choose timezone UTC"));
        }
        Ok(candidates)
    }

    impl LocalZone for OsLocalZone {
        fn local_at(&self, utc_ms: i64) -> Result<PrimitiveDateTime> {
            local_at(&dynamic_zone()?, utc_ms)
        }

        fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
            resolve_in(&dynamic_zone()?, local)
        }

        fn stamp(&self, from: Date, through: Date) -> Result<(String, String)> {
            supported_year(from.year())?;
            supported_year(through.year())?;
            if from > through {
                return Err(internal("Invalid local timezone rule horizon"));
            }
            let zone = dynamic_zone()?;
            let end = zone
                .key
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(zone.key.len());
            let key = String::from_utf16(&zone.key[..end]).map_err(|_| {
                internal("Windows returned an invalid timezone key; check OS timezone settings")
            })?;
            let identity = format!("windows:{}", if key.is_empty() { "custom" } else { &key });
            let mut rules = format!("disabled:{};", zone.dynamic_daylight_time_disabled);
            for year in from.year()..=through.year() {
                rules.push_str(&format!("{year}:{};", rule_text(&yearly(&zone, year)?)));
            }
            Ok((identity, sha256_hex(&rules)))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn eastern() -> DynamicZone {
            let mut zone = DynamicZone {
                info: ZoneInformation::default(),
                key: [0; 128],
                dynamic_daylight_time_disabled: 0,
            };
            for (dst, src) in zone
                .key
                .iter_mut()
                .zip("Eastern Standard Time".encode_utf16())
            {
                *dst = src;
            }
            zone.info = yearly(&zone, 2026).unwrap();
            zone
        }

        fn civil(year: i32, month: Month, day: u8, hour: u8, minute: u8) -> PrimitiveDateTime {
            Date::from_calendar_date(year, month, day)
                .unwrap()
                .with_hms(hour, minute, 0)
                .unwrap()
        }

        #[test]
        fn m3_review_clock_endpoint_skips_only_unrepresentable_candidates() {
            let mut zone = eastern();
            zone.key = [0; 128];
            for (dst, src) in zone.key.iter_mut().zip("Pacific SA Standard Time".encode_utf16()) {
                *dst = src;
            }
            zone.info = yearly(&zone, 9999).unwrap();
            let endpoint = civil(9999, Month::December, 31, 20, 30);
            let candidates = resolve_in(&zone, endpoint).unwrap();
            assert_eq!(candidates.iter().map(|ms| crate::util::rfc3339(*ms)).collect::<Vec<_>>(),
                ["9999-12-31T23:30:00.000Z"]);
            let outside = civil(9999, Month::December, 31, 23, 30);
            assert!(resolve_in(&zone, outside).unwrap_err().message.contains("representable"));
            assert!(resolve_in(&eastern(), civil(2026, Month::March, 8, 2, 30)).unwrap().is_empty());
        }

        #[test]
        fn m3_clock_windows_dynamic_rules_skip_gap_and_resolve_both_fold_instants() {
            let zone = eastern();
            let gap = civil(2026, Month::March, 8, 2, 30);
            assert!(resolve_in(&zone, gap).unwrap().is_empty());
            let fold = civil(2026, Month::November, 1, 1, 30);
            let candidates = resolve_in(&zone, fold).unwrap();
            assert_eq!(
                candidates
                    .iter()
                    .map(|ms| crate::util::rfc3339(*ms))
                    .collect::<Vec<_>>(),
                ["2026-11-01T05:30:00.000Z", "2026-11-01T06:30:00.000Z"]
            );
            for ms in candidates {
                assert_eq!(local_at(&zone, ms).unwrap(), fold);
            }
        }

        #[test]
        fn m3_clock_windows_uses_historical_year_rules_not_current_rules() {
            let zone = eastern();
            let march = civil(2006, Month::March, 15, 2, 30);
            let candidates = resolve_in(&zone, march).unwrap();
            assert_eq!(candidates.len(), 1);
            assert_eq!(
                crate::util::rfc3339(candidates[0]),
                "2006-03-15T07:30:00.000Z"
            );
            let fold = civil(2006, Month::October, 29, 1, 30);
            assert_eq!(
                resolve_in(&zone, fold)
                    .unwrap()
                    .iter()
                    .map(|ms| crate::util::rfc3339(*ms))
                    .collect::<Vec<_>>(),
                ["2006-10-29T05:30:00.000Z", "2006-10-29T06:30:00.000Z"]
            );
        }
    }
}

#[cfg(all(test, not(windows)))]
mod unsupported_tests {
    use super::*;

    #[test]
    fn m3_clock_os_local_unavailable_is_actionable_without_utc_fallback() {
        let zone = OsLocalZone;
        let date = time::Date::from_calendar_date(2026, time::Month::January, 1).unwrap();
        for error in [
            zone.local_at(0).unwrap_err(),
            zone.resolve(date.midnight()).unwrap_err(),
            zone.stamp(date, date).unwrap_err(),
        ] {
            assert!(error.message.contains("timezone UTC"));
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::clock::{
        next_slot, select_due, DueSelection, LocalZone, Repeat, RetiredSlots, Zone,
    };
    use time::{Date, Month, Time};

    #[test]
    fn m3_clock_os_local_read_only_round_trip_and_stable_rule_stamp() {
        let zone = OsLocalZone;
        let now = crate::util::now_ms();
        let local = zone.local_at(now).unwrap();
        let candidates = zone.resolve(local).unwrap();
        assert!(
            candidates.contains(&now),
            "real UTC instant must round-trip"
        );
        assert!(candidates.windows(2).all(|pair| pair[0] < pair[1]));
        let start = Date::from_calendar_date(local.year(), Month::January, 1).unwrap();
        let end = Date::from_calendar_date(local.year() + 1, Month::December, 31).unwrap();
        let first = zone.stamp(start, end).unwrap();
        assert!(!first.0.is_empty() && !first.1.is_empty());
        assert_eq!(first, zone.stamp(start, end).unwrap());
        for month in [Month::January, Month::July, Month::December] {
            let utc = Date::from_calendar_date(local.year(), month, 15)
                .unwrap()
                .with_time(Time::from_hms(12, 34, 0).unwrap());
            let ms = crate::clock::timestamp(utc).unwrap();
            let nominal = zone.local_at(ms).unwrap();
            let candidates = zone.resolve(nominal).unwrap();
            assert!(candidates.contains(&ms));
            for candidate in candidates {
                assert_eq!(zone.local_at(candidate).unwrap(), nominal);
            }
        }
    }

    #[test]
    fn m3_clock_os_local_rejects_unsupported_year_precision_and_horizon() {
        let zone = OsLocalZone;
        let date = Date::from_calendar_date(1600, Month::January, 1).unwrap();
        assert!(zone
            .local_at(crate::clock::timestamp(date.midnight()).unwrap())
            .is_err());
        assert!(zone.resolve(date.midnight()).is_err());
        assert!(zone.stamp(date, date).is_err());
        let date = Date::from_calendar_date(2026, Month::January, 1).unwrap();
        assert!(zone
            .resolve(date.with_hms_nano(0, 0, 0, 1).unwrap())
            .is_err());
        assert!(zone.stamp(date.next_day().unwrap(), date).is_err());
    }

    #[test]
    fn m3_clock_os_local_saved_future_cursor_is_stable() {
        let zone = OsLocalZone;
        let repeat = Repeat::Weekly {
            weekdays: vec![1, 2, 3, 4, 5, 6, 7],
            hour: 12,
            minute: 0,
            timezone: Zone::Local,
        };
        let now = crate::util::now_ms();
        let empty = RetiredSlots::default();
        let saved = next_slot(&repeat, now, &empty, &zone).unwrap();
        assert!(saved.utc_ms > now);
        assert!(matches!(
            select_due(&repeat, &saved, now, &empty, &zone).unwrap(),
            DueSelection::NotDue
        ));
    }
}
