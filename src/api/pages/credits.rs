//! Song credits (`MPTC<video_id>`), fetched signed out.

use serde::Deserialize;

use crate::api::{
    Result, err,
    innertube::{Error, Query, masks},
    parse::Runs,
    video_id,
};

/// One heading of a song's credits and the names listed under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credit {
    pub role: String,
    pub names: Vec<String>,
}

/// Empty when YouTube has no credits for the song (such as plain channel videos).
pub(super) async fn credits(q: &Query, id: &str) -> Result<Vec<Credit>> {
    let browse_id = format!("MPTC{}", video_id(id)?);
    let q = q.clone().field_mask(masks::CREDITS);
    match q.browse(&browse_id, None).await {
        Ok(json) => parse(&json),
        // Plain channel videos have no credits page at all.
        Err(Error::Status(404, _)) => Ok(Vec::new()),
        Err(e) => Err(err(e)),
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Response {
    on_response_received_actions: Vec<Action>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Action {
    open_popup_action: OpenPopup,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct OpenPopup {
    popup: Popup,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Popup {
    dismissable_dialog_renderer: Dialog,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Dialog {
    sections: Vec<Section>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Section {
    dismissable_dialog_content_section_renderer: ContentSection,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ContentSection {
    title: Runs,
    subtitle: Runs,
}

fn parse(json: &str) -> Result<Vec<Credit>> {
    let response: Response = serde_json::from_str(json).map_err(err)?;
    let credits = response
        .on_response_received_actions
        .into_iter()
        .flat_map(|a| {
            a.open_popup_action
                .popup
                .dismissable_dialog_renderer
                .sections
        })
        .filter_map(|item| {
            let section = item.dismissable_dialog_content_section_renderer;
            let role = section.title.text().trim().to_owned();
            if role.is_empty() {
                return None;
            }
            let names: Vec<String> = section
                .subtitle
                .text()
                .lines()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
            (!names.is_empty()).then_some(Credit { role, names })
        })
        .collect();
    Ok(credits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_credit_sections_and_skips_blanks() {
        let json = r#"{"onResponseReceivedActions":[{"openPopupAction":{"popup":{"dismissableDialogRenderer":{"sections":[
            {"dismissableDialogContentSectionRenderer":{
                "title":{"runs":[{"text":"  Performed by  "}]},
                "subtitle":{"runs":[{"text":"Tame Impala"},{"text":"\n"},{"text":"  Kevin Parker  "}]}}},
            {"dismissableDialogContentSectionRenderer":{
                "title":{"runs":[{"text":"Written by"}]},
                "subtitle":{"runs":[{"text":"Kevin Parker"}]}}},
            {"dismissableDialogContentSectionRenderer":{
                "title":{"runs":[{"text":""}]},
                "subtitle":{"runs":[{"text":"Ignored"}]}}},
            {"dismissableDialogContentSectionRenderer":{
                "title":{"runs":[{"text":"Produced by"}]},
                "subtitle":{"runs":[{"text":"  \n  "}]}}}
        ]}}}}]}"#;
        let list = parse(json).unwrap();
        assert_eq!(
            list,
            [
                Credit {
                    role: "Performed by".into(),
                    names: vec!["Tame Impala".into(), "Kevin Parker".into()],
                },
                Credit {
                    role: "Written by".into(),
                    names: vec!["Kevin Parker".into()],
                },
            ]
        );
        assert!(parse("{}").unwrap().is_empty());
        assert!(parse("not json").is_err());
    }
}
