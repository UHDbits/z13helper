//! Fail-closed hardware apply sequencing.

use crate::curve::{Curve, fan_protection_required};
use crate::error::DaemonError;
use crate::profile::{FanControlMode, default_cpu_temp_limit, stock_fan_curves};
use crate::protocol::{ApplyRequest, TdpState};

/// When written PPT limits count as applied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PptCheck {
    /// Once the hardware reports them. Only for a write that a `Held` one follows.
    Taken,
    /// Once they also outlast the BIOS's delayed rewrites.
    Held,
}

/// Hardware operations owned by `z13helperd`.
pub trait Daemon {
    fn ppd_set(&mut self, profile: Option<&str>) -> Result<Option<String>, DaemonError>;
    /// Returns a warning when firmware held the limits but capped fast PPT.
    fn tdp_set(&mut self, limits: TdpState, check: PptCheck)
    -> Result<Option<String>, DaemonError>;
    fn firmware_fans_set(
        &mut self,
        curves: &[Curve; 2],
        effective_pl1: u32,
    ) -> Result<(), DaemonError>;
    fn direct_fans_set(
        &mut self,
        curves: &[Curve; 2],
        effective_pl1: u32,
    ) -> Result<(), DaemonError>;
    fn fans_release(&mut self) -> Result<(), DaemonError>;
    /// PL1 the hardware is running at now.
    fn current_pl1(&self) -> Result<u32, DaemonError>;
    fn cpu_temp_limit_set(&mut self, temperature_c: u8) -> Result<(), DaemonError>;
    fn undervolt_set(&mut self, cpu_co: i32) -> Result<(), DaemonError>;
    fn undervolt_available(&self) -> bool;
}

fn selected_curves(request: &ApplyRequest) -> [Curve; 2] {
    request
        .fan_curves
        .unwrap_or_else(|| stock_fan_curves(request.ppd_profile.as_deref()))
}

/// Write the request's fans for the PL1 they will run under: the request's
/// own PPT, or the hardware's current PL1 when the request leaves PPT alone.
pub fn set_fans(daemon: &mut impl Daemon, request: &ApplyRequest) -> Result<(), DaemonError> {
    let curves = selected_curves(request);
    let pl1 = match request.effective_pl1() {
        Some(pl1) => pl1,
        None => daemon.current_pl1()?,
    };
    match request.fan_mode {
        FanControlMode::Firmware => daemon.firmware_fans_set(&curves, pl1),
        FanControlMode::Direct => daemon.direct_fans_set(&curves, pl1),
    }
}

/// Apply one flattened request. The daemon serializes calls to this function.
///
/// PPD selects the firmware policy first. For high-power requests, fan
/// protection is installed before custom PPT. For safe requests, power is
/// lowered before fan protection is relaxed. PPT is written no more often than
/// needed: overlapping SMU and BIOS updates are suspected of hanging the machine.
pub fn apply_request(
    daemon: &mut impl Daemon,
    request: &ApplyRequest,
) -> Result<Vec<String>, DaemonError> {
    request.validate().map_err(DaemonError::Rejected)?;

    let mut warnings = Vec::new();
    if let Some(warning) = daemon.ppd_set(request.ppd_profile.as_deref())? {
        warnings.push(warning);
    }

    let limits = request.effective_power_limits();
    let mut tdp_warning = None;
    if request
        .effective_pl1()
        .is_some_and(|pl1| fan_protection_required(pl1, request.disable_high_power_fan_protection))
    {
        set_fans(daemon, request)?;
        if let Some(limits) = limits {
            tdp_warning = daemon.tdp_set(limits, PptCheck::Held)?;
        }
    } else if request.fan_curves.is_some() && request.fan_mode == FanControlMode::Direct {
        // Direct mode writes only the EC, so PPT set before it stays set.
        if let Some(limits) = limits {
            tdp_warning = daemon.tdp_set(limits, PptCheck::Held)?;
        }
        set_fans(daemon, request)?;
    } else {
        // Power must be down before fans relax, but need not outlast the
        // BIOS yet: the write after the fans waits for that.
        if let Some(limits) = limits {
            daemon.tdp_set(limits, PptCheck::Taken)?;
        }
        if request.fan_curves.is_some() {
            set_fans(daemon, request)?;
        } else {
            daemon.fans_release()?;
        }
        // ASUS fan-mode WMI writes make the BIOS reapply its own PPT table.
        if let Some(limits) = limits {
            tdp_warning = daemon.tdp_set(limits, PptCheck::Held)?;
        }
    }
    warnings.extend(tdp_warning);

    if daemon.undervolt_available() {
        daemon.cpu_temp_limit_set(request.cpu_temp_limit)?;
        if let Some(offset) = request.undervolt {
            daemon.undervolt_set(offset)?;
        }
    } else {
        // Every request carries a limit; only a chosen one is worth a warning.
        if request.cpu_temp_limit != default_cpu_temp_limit() {
            warnings.push("ryzen_smu is unavailable; APU temperature limit was not applied".into());
        }
        if request.undervolt.is_some() {
            warnings.push("ryzen_smu is unavailable; undervolt was not applied".into());
        }
    }
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::profile::Profile;

    #[derive(Default)]
    struct RecordingDaemon {
        calls: RefCell<Vec<String>>,
        fail_at: Option<&'static str>,
        uv: bool,
        pl1: u32,
        tdp_warning: Option<&'static str>,
    }

    impl RecordingDaemon {
        fn call(&self, name: impl Into<String>) -> Result<(), DaemonError> {
            let name = name.into();
            let key = name.split(':').next().unwrap_or_default().to_owned();
            self.calls.borrow_mut().push(name);
            if self.fail_at == Some(key.as_str()) {
                Err(DaemonError::Rejected(format!("{key} failed")))
            } else {
                Ok(())
            }
        }
    }

    impl Daemon for RecordingDaemon {
        fn ppd_set(&mut self, profile: Option<&str>) -> Result<Option<String>, DaemonError> {
            self.call(format!("ppd:{}", profile.unwrap_or("off")))?;
            Ok(None)
        }
        fn tdp_set(
            &mut self,
            limits: TdpState,
            check: PptCheck,
        ) -> Result<Option<String>, DaemonError> {
            self.call(format!(
                "tdp:{}/{}/{}/{}/{} {check:?}",
                limits.pl1_spl, limits.pl2_sppt, limits.fppt, limits.apu_sppt, limits.platform_sppt
            ))?;
            Ok(self.tdp_warning.map(str::to_owned))
        }
        fn firmware_fans_set(&mut self, _: &[Curve; 2], pl1: u32) -> Result<(), DaemonError> {
            self.call(format!("firmware-fans:{pl1}"))
        }
        fn direct_fans_set(&mut self, _: &[Curve; 2], pl1: u32) -> Result<(), DaemonError> {
            self.call(format!("direct-fans:{pl1}"))
        }
        fn fans_release(&mut self) -> Result<(), DaemonError> {
            self.call("fans-release")
        }
        fn current_pl1(&self) -> Result<u32, DaemonError> {
            Ok(self.pl1)
        }
        fn cpu_temp_limit_set(&mut self, temperature_c: u8) -> Result<(), DaemonError> {
            self.call(format!("cpu-temp:{temperature_c}"))
        }
        fn undervolt_set(&mut self, offset: i32) -> Result<(), DaemonError> {
            self.call(format!("undervolt:{offset}"))
        }
        fn undervolt_available(&self) -> bool {
            self.uv
        }
    }

    fn request(pl1: u32) -> ApplyRequest {
        let mut profile = Profile::builtin("gaming", "Gaming");
        profile.apply_power_limits = true;
        profile.pl1_spl = pl1;
        profile.pl2_sppt = pl1.max(80);
        profile.fppt = pl1.max(90);
        profile.apply_fan_curve = true;
        ApplyRequest::from_profile(&profile, false)
    }

    #[test]
    fn high_power_prepares_fans_before_tdp() {
        let mut daemon = RecordingDaemon::default();
        apply_request(&mut daemon, &request(80)).unwrap();
        let calls = daemon.calls.borrow();
        let fan = calls
            .iter()
            .position(|v| v.starts_with("firmware-fans:"))
            .unwrap();
        let tdp = calls.iter().position(|v| v.starts_with("tdp:")).unwrap();
        assert!(fan < tdp);
    }

    #[test]
    fn every_apply_stage_stops_before_a_later_hardware_stage() {
        let mut request = request(80);
        request.undervolt = Some(-10);
        for stage in ["ppd", "firmware-fans", "tdp", "cpu-temp", "undervolt"] {
            let mut daemon = RecordingDaemon {
                fail_at: Some(stage),
                uv: true,
                ..Default::default()
            };
            assert!(
                apply_request(&mut daemon, &request).is_err(),
                "stage {stage}"
            );
            let calls = daemon.calls.into_inner();
            let failed = calls
                .iter()
                .position(|call| call.split(':').next() == Some(stage))
                .expect("the injected stage was called");
            assert_eq!(calls.len(), failed + 1, "stage {stage} ran later work");
        }
    }

    #[test]
    fn confirmed_override_does_not_install_protected_fans() {
        let mut request = request(80);
        request.disable_high_power_fan_protection = true;
        request.fan_curves = None;
        let mut daemon = RecordingDaemon::default();
        apply_request(&mut daemon, &request).unwrap();
        let calls = daemon.calls.into_inner();
        assert!(calls.iter().any(|call| call == "fans-release"));
        assert!(!calls.iter().any(|call| call.starts_with("firmware-fans:")));
    }

    #[test]
    fn fans_without_ppt_follow_the_current_hardware_pl1() {
        let mut request = request(60);
        request.ppd_profile = None;
        request.power_limits = None;
        let mut daemon = RecordingDaemon {
            pl1: 90,
            ..Default::default()
        };
        apply_request(&mut daemon, &request).unwrap();
        assert_eq!(daemon.calls.into_inner(), ["ppd:off", "firmware-fans:90"]);
    }

    #[test]
    fn capped_power_limit_is_reported_once_as_a_warning() {
        for pl1 in [18, 80] {
            let mut daemon = RecordingDaemon {
                tdp_warning: Some("firmware capped fast PPT at 86 W"),
                uv: true,
                ..Default::default()
            };
            let warnings = apply_request(&mut daemon, &request(pl1)).unwrap();
            assert_eq!(warnings, ["firmware capped fast PPT at 86 W"], "PL1 {pl1}");
        }
    }

    #[test]
    fn safe_power_is_lowered_before_fan_writes_and_reasserted_after() {
        // ASUS fan-mode WMI writes make the BIOS reapply its own PPT table.
        for fan_curves in [true, false] {
            let mut request = request(18);
            if !fan_curves {
                request.fan_curves = None;
            }
            let mut daemon = RecordingDaemon::default();
            apply_request(&mut daemon, &request).unwrap();
            let calls = daemon.calls.into_inner();
            let fan = calls
                .iter()
                .position(|v| v.starts_with("firmware-fans:") || v == "fans-release")
                .unwrap();
            let first_tdp = calls.iter().position(|v| v.starts_with("tdp:")).unwrap();
            assert!(first_tdp < fan, "{calls:?}");
            let last_tdp = calls.iter().rposition(|v| v.starts_with("tdp:")).unwrap();
            assert!(fan < last_tdp, "{calls:?}");
            assert!(calls[last_tdp].ends_with("Held"), "{calls:?}");
        }
    }

    #[test]
    fn direct_fans_need_only_one_held_power_write_before_them() {
        // Direct mode writes the EC, not the ASUS WMI that resets PPT.
        let mut request = request(60);
        request.fan_mode = FanControlMode::Direct;
        let mut daemon = RecordingDaemon::default();
        apply_request(&mut daemon, &request).unwrap();
        let calls = daemon.calls.into_inner();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].starts_with("ppd:"), "{calls:?}");
        assert!(
            calls[1].starts_with("tdp:") && calls[1].ends_with("Held"),
            "{calls:?}"
        );
        assert_eq!(calls[2], "direct-fans:60");
    }

    #[test]
    fn temperature_limit_is_applied_before_undervolt() {
        let mut request = request(60);
        request.cpu_temp_limit = 88;
        request.undervolt = Some(-10);
        let mut daemon = RecordingDaemon {
            uv: true,
            ..Default::default()
        };
        apply_request(&mut daemon, &request).unwrap();
        let calls = daemon.calls.into_inner();
        let temperature = calls.iter().position(|call| call == "cpu-temp:88").unwrap();
        let undervolt = calls
            .iter()
            .position(|call| call == "undervolt:-10")
            .unwrap();
        assert!(temperature < undervolt);
    }

    #[test]
    fn missing_ryzen_smu_is_reported_only_for_settings_that_need_it() {
        let mut request = request(60);
        let warnings = |request: &ApplyRequest| {
            apply_request(&mut RecordingDaemon::default(), request)
                .unwrap()
                .len()
        };
        assert_eq!(warnings(&request), 0);
        request.cpu_temp_limit = 88;
        assert_eq!(warnings(&request), 1);
        request.undervolt = Some(-10);
        assert_eq!(warnings(&request), 2);
    }

    #[test]
    fn stock_profiles_run_ppd_write_distinct_power_tables_and_release_fans() {
        for (id, ppd, tdp) in [
            ("silent", "power-saver", "tdp:40/55/55/70/70"),
            ("balanced", "balanced", "tdp:52/71/70/70/70"),
            ("turbo", "performance", "tdp:70/86/86/70/70"),
        ] {
            let profile = Profile::builtin(id, id);
            let request = ApplyRequest::from_profile(&profile, false);
            let mut daemon = RecordingDaemon::default();
            apply_request(&mut daemon, &request).unwrap();
            assert_eq!(
                daemon.calls.into_inner(),
                [
                    format!("ppd:{ppd}"),
                    format!("{tdp} Taken"),
                    "fans-release".into(),
                    format!("{tdp} Held"),
                ],
                "{id}"
            );
        }
    }
}
