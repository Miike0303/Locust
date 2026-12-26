mod archive_replace;
pub mod binary_search;
pub mod dialogic;
mod discovery;
pub mod dotnet_metadata;
mod file_workers;
pub mod godot_dialogic;
pub mod godot_pck;
pub mod html_game;
pub mod qsp;
pub mod renpy;
mod renpy_pickle;
mod revision;
mod rgss_vocab;
pub mod rpgmaker_lang;
pub mod rpgmaker_mv;
mod rpgmaker_plugins;
pub mod rpgmaker_vxa;
pub mod sugarcube;
pub mod unity;
pub mod unity_fs;
pub mod unity_serialized;
mod unity_types;
pub mod unreal;
pub mod unreal_iostore;
pub mod unreal_iostore_native;
pub mod unreal_locres;
pub mod unreal_pak;
mod util;
pub mod vntextpatch;
pub mod wolf_rpg;
// tyrano before kirikiri: both may see loose .ks; Tyrano claims data/scenario/ + tyrano/ trees.
pub mod gswin;
pub mod kirikiri;
pub mod kirikiri_scn;
pub mod kirikiri_xp3;
pub mod liarsoft;
pub mod nscripter;
pub mod tyrano;
pub mod tyrano_asar;
pub mod tyrano_nw;
pub mod yuris;
pub mod yuris_ypf;

use locust_core::extraction::FormatRegistry;

pub fn default_registry() -> FormatRegistry {
    let mut r = FormatRegistry::new();
    // File-only positive detection must precede plugins that inspect a selected
    // file's parent. Existing formats keep their relative first-match order.
    r.register(Box::new(godot_dialogic::GodotDialogicPlugin::new()));
    r.register(Box::new(rpgmaker_mv::RpgMakerMvPlugin::new()));
    r.register(Box::new(rpgmaker_vxa::RpgMakerVxaPlugin::new()));
    r.register(Box::new(renpy::RenPyPlugin::new()));
    r.register(Box::new(wolf_rpg::WolfRpgPlugin::new()));
    r.register(Box::new(sugarcube::SugarCubePlugin::new()));
    r.register(Box::new(unreal::UnrealPlugin::new()));
    r.register(Box::new(unity::UnityPlugin::new()));
    // html-game must be AFTER sugarcube (more specific wins first)
    r.register(Box::new(html_game::HtmlGamePlugin::new()));
    r.register(Box::new(qsp::QspPlugin::new()));
    // Compiled scenes before kirikiri: a game whose scenario is PSB `.scn`
    // files has only system scripts as `.ks`.
    r.register(Box::new(kirikiri_scn::KirikiriScnPlugin::new()));
    // tyrano before kirikiri so TyranoBuilder dirs are not claimed as KiriKiri.
    r.register(Box::new(tyrano::TyranoPlugin::new()));
    r.register(Box::new(kirikiri::KirikiriPlugin::new()));
    r.register(Box::new(yuris::YurisPlugin::new()));
    r.register(Box::new(nscripter::NScripterPlugin::new()));
    r.register(Box::new(liarsoft::LiarSoftPlugin::new()));
    r.register(Box::new(gswin::GsWinPlugin::new()));
    // vntextpatch last: only claims folders of {"message":...} JSON, so it
    // never shadows a real game format detected above.
    r.register(Box::new(vntextpatch::VnTextPatchPlugin::new()));
    r
}

#[cfg(test)]
mod tests {
    #[test]
    fn each_format_has_a_description_in_both_languages_of_the_app() {
        for catalog in [
            include_str!("../../../apps/desktop/src/lib/i18n/en.ts"),
            include_str!("../../../apps/desktop/src/lib/i18n/es.ts"),
        ] {
            for format in super::default_registry().list() {
                let key = format!("\"format.desc.{}\":", format.id);
                assert!(catalog.contains(&key), "missing {key}");
            }
        }
    }
}

#[cfg(test)]
mod recovery_discovery_tests;
