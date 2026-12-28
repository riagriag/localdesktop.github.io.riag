//! The desktop and the account in "Additional settings in the app" in Android's App info
//! (`SettingsActivity`).

use super::application_context::ApplicationContext;
use crate::android::proot::{
    account, backup,
    desktops::{self, DESKTOPS},
    setup,
};
use jni::{
    objects::{JClass, JObject, JString},
    sys::{jboolean, jint, JNI_FALSE, JNI_TRUE},
    JNIEnv,
};

fn text(env: &mut JNIEnv, text: &JString) -> String {
    env.get_string(text).map(Into::into).unwrap_or_default()
}

/// Null if there is none.
fn problem<'a>(env: &mut JNIEnv<'a>, result: Result<(), &str>) -> JString<'a> {
    let problem = result.err().and_then(|it| env.new_string(it).ok());
    problem.unwrap_or_default()
}

/// The names of the desktops, one per line, or nothing while setup asks for one. Called before the
/// others.
#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeDesktops<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass,
    files_dir: JString,
    library_dir: JString,
) -> JString<'a> {
    let (files_dir, library_dir) = (text(&mut env, &files_dir), text(&mut env, &library_dir));
    ApplicationContext::set(files_dir.into(), library_dir.into());
    let names: Vec<_> = DESKTOPS.iter().map(|it| it.name).collect();
    let names = account::current().map(|_| names.join("\n"));
    env.new_string(names.unwrap_or_default())
        .unwrap_or_default()
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeChosenDesktop(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    let chosen = desktops::chosen().id;
    DESKTOPS.iter().position(|it| it.id == chosen).unwrap_or(0) as jint
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeChooseDesktop(
    _env: JNIEnv,
    _class: JClass,
    index: jint,
) {
    if let Err(error) = desktops::choose(DESKTOPS[index as usize].id) {
        log::error!("Failed to save the desktop: {error}");
    }
}

/// That of the next start.
#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeName<'a>(
    env: JNIEnv<'a>,
    _class: JClass,
) -> JString<'a> {
    let name = account::new_name().or_else(|| Some(account::current()?.name));
    env.new_string(name.unwrap_or_default()).unwrap_or_default()
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeChooseName<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass,
    name: JString,
) -> JString<'a> {
    let name = text(&mut env, &name).to_lowercase();
    problem(&mut env, account::choose_name(&name))
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeCheckPassword<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass,
    password: JString,
) -> JString<'a> {
    let password = text(&mut env, &password);
    problem(&mut env, account::check_password(&password))
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeChangePassword<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass,
    password: JString,
) -> JString<'a> {
    let password = text(&mut env, &password);
    let account = account::current().ok_or("There is no user");
    let result = account.and_then(|it| account::change_password(&it, &password));
    problem(&mut env, result)
}

fn report_progress(env: &mut JNIEnv, activity: &JObject, status: &str) {
    let _ = env.with_local_frame(8, |env| {
        let text = env.new_string(status)?;
        env.call_method(
            activity,
            "onBackupProgress",
            "(Ljava/lang/String;)V",
            &[(&text).into()],
        )?;
        Ok::<(), jni::errors::Error>(())
    });
}

fn answer<'a>(env: &mut JNIEnv<'a>, result: Result<String, String>) -> JString<'a> {
    let text = match result {
        Ok(ok) => format!("OK:{ok}"),
        Err(err) => format!("ERR:{err}"),
    };
    env.new_string(text).unwrap_or_default()
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeHasLinux(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    if setup::rootfs_missing() {
        JNI_FALSE
    } else {
        JNI_TRUE
    }
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeBackup<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass,
    fd: jint,
    include_tmp: jboolean,
    include_cache: jboolean,
    activity: JObject,
) -> JString<'a> {
    let result = backup::backup(
        fd,
        include_tmp == JNI_TRUE,
        include_cache == JNI_TRUE,
        |status| report_progress(&mut env, &activity, status),
    );
    answer(&mut env, result)
}

#[no_mangle]
pub extern "system" fn Java_io_github_localdesktop_SettingsActivity_nativeRestore<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass,
    fd: jint,
    activity: JObject,
) -> JString<'a> {
    let result = backup::restore(fd, |status| report_progress(&mut env, &activity, status));
    answer(&mut env, result)
}
