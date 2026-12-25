#![cfg(target_os = "android")]

#[unsafe(no_mangle)]
fn android_main(app: gpui_platform_android::AndroidApp) {
    dirigent_desktop::android_main(app);
}
