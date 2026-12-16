// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    input::F1_MODEL,
    live::observe::{Discovery, ModelChoice, Profile},
};
use std::{io::Read, path::Path};

// This probe only ranks candidates. Neither a profile nor a calibration may be
// inferred from rows that predate device identities.
pub(super) fn legacy_f1(folder: &Path) -> bool {
    std::fs::File::open(folder.join("battery_samples.v1.csv")).is_ok_and(probe)
}
fn probe(file: impl Read) -> bool {
    let mut csv = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(file.take(1024 * 1024));
    let Ok(headers) = csv.headers() else {
        return false;
    };
    let model = headers.iter().position(|v| v == "model");
    let device = headers.iter().position(|v| v == "device_id");
    for row in csv.records().take(50) {
        let Ok(row) = row else { return false };
        if device
            .and_then(|i| row.get(i))
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("373b:11d9:"))
            || model
                .and_then(|i| row.get(i))
                .is_some_and(|v| v.to_ascii_lowercase().contains("atk f1 v2 ultimate"))
        {
            return true;
        }
    }
    false
}

pub(super) fn recommend(c: &mut ModelChoice, legacy: bool) -> bool {
    if legacy
        && c.selected_model_id.is_none()
        && c.recommended_model_id.is_none()
        && c.candidates.iter().any(|m| m.id == F1_MODEL)
    {
        c.recommended_model_id = Some(F1_MODEL.into());
        return true;
    }
    false
}

#[derive(Clone, Debug)]
pub(super) enum Hint {
    Confirm {
        choice: ModelChoice,
        model: String,
        from_history: bool,
    },
    Unknown(String),
}

impl Hint {
    pub(super) fn target(&self) -> (&str, Option<&str>) {
        match self {
            Self::Confirm { choice, model, .. } => (choice.uid.as_str(), Some(model.as_str())),
            Self::Unknown(id) => (id.as_str(), None),
        }
    }
}

pub(super) fn hint(
    d: &Discovery,
    profile: Option<&Profile>,
    has_reading: bool,
    legacy: bool,
    previous: Option<&Hint>,
) -> Option<Hint> {
    if d.status == "unregistered_ecosystem_device" && !has_reading && d.endpoints.is_empty() {
        return d.unregistered.first().map(|id| Hint::Unknown(id.clone()));
    }
    let pending_only = d.status == "model_confirmation_required" && d.endpoints.is_empty();
    let c = d.choices.iter().find(|c| {
        if c.selected_model_id.is_some() || c.candidates.is_empty() {
            return false;
        }
        if pending_only {
            return true;
        }
        let active = profile.map_or_else(
            || d.preferred_uid.as_deref() == Some(c.uid.as_str()),
            |p| p.contains(&c.uid),
        );
        active
            && d.endpoints
                .iter()
                .any(|e| e.uid == c.uid && e.model_id.starts_with("unbound_"))
    })?;
    let mut choice = c.clone();
    let from_history = recommend(&mut choice, legacy);
    let prior = match previous {
        Some(Hint::Confirm {
            choice: old, model, ..
        }) if old.uid == c.uid => Some(model),
        _ => None,
    };
    let model = prior
        .filter(|id| c.candidates.iter().any(|m| &m.id == *id))
        .or(choice
            .recommended_model_id
            .as_ref()
            .filter(|id| c.candidates.iter().any(|m| &m.id == *id)))
        .unwrap_or(&c.candidates[0].id)
        .clone();
    Some(Hint::Confirm {
        choice,
        model,
        from_history,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{Registry, observe::Endpoint};
    #[test]
    fn recommendations_probe_old_csv_up_to_fifty_rows() {
        assert!(probe("\u{feff}model\nATK F1 V2 Ultimate (8K)\n".as_bytes()));
        let rows = |n| format!("device_id\n{}373B:11D9:old\n", "other\n".repeat(n));
        assert!(probe(rows(49).as_bytes()));
        assert!(!probe(rows(50).as_bytes()));
        assert!(!probe("model,device_id\nOther,373b:11d90:test".as_bytes()));
        assert!(!probe(&b"model\n\xff\n"[..]));
    }
    fn shared() -> Discovery {
        let mut d = Discovery::default();
        let f1 = Registry::load().unwrap().model_for(F1_MODEL, None).unwrap();
        let mut other = f1.clone();
        other.id = "other".into();
        other.name = "其他型号".into();
        d.status = "ready";
        d.preferred_uid = Some("radio".into());
        d.choices.push(ModelChoice {
            uid: "radio".into(),
            vid_pid: "373B:11D9".into(),
            candidates: vec![other, f1],
            selected_model_id: None,
            recommended_model_id: None,
            wired: false,
        });
        d.endpoints.push(Endpoint {
            uid: "radio".into(),
            wired: false,
            last_at: None,
            model_id: "unbound_compx".into(),
            model_name: "待确认".into(),
        });
        d
    }
    #[test]
    fn suggestion_cannot_bind_or_override_identity_or_manual_choice() {
        let mut d = shared();
        let profile = d.endpoints[0].profile();
        let Some(Hint::Confirm {
            choice,
            model,
            from_history,
        }) = hint(&d, Some(&profile), true, true, None)
        else {
            panic!()
        };
        assert!(from_history);
        assert_eq!(model, F1_MODEL);
        assert!(d.choices[0].recommended_model_id.is_none());
        assert!(d.choices[0].selected_model_id.is_none());
        let prior = Hint::Confirm {
            choice,
            model: "other".into(),
            from_history,
        };
        assert!(
            matches!(hint(&d,None,false,true,Some(&prior)),Some(Hint::Confirm{model,..}) if model=="other")
        );
        d.choices[0].recommended_model_id = Some("other".into());
        assert!(
            matches!(hint(&d,None,false,true,None),Some(Hint::Confirm{model,from_history:false,..}) if model=="other")
        );
        d.endpoints[0].model_id = "other".into();
        assert!(hint(&d, None, false, true, None).is_none());
        d.endpoints.clear();
        d.status = "model_confirmation_required";
        assert!(matches!(
            hint(&d, None, false, true, None),
            Some(Hint::Confirm { .. })
        ));
        d.choices[0].selected_model_id = Some("other".into());
        assert!(hint(&d, None, false, true, None).is_none());
    }
    #[test]
    fn unknown_hint_never_relabels_a_valid_or_cached_reading() {
        let mut d = Discovery::default();
        d.status = "unregistered_ecosystem_device";
        d.unregistered.push("320F:5088".into());
        assert!(
            matches!(hint(&d,None,false,false,None),Some(Hint::Unknown(id)) if id=="320F:5088")
        );
        assert!(hint(&d, None, true, false, None).is_none());
        d.status = "ready";
        assert!(hint(&d, None, false, false, None).is_none());
    }
}
