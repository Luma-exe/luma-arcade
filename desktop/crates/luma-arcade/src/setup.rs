//! The first-run page that asks for the server address, and a message box
//! for errors before there is a window.

/// The setup page. It posts `{"server": "..."}` over `window.ipc`; the app
/// answers with `window.showError(message)` or loads the server.
pub fn page(prefill: Option<&str>, error: &str) -> String {
    let prefill = serde_json::to_string(prefill.unwrap_or("")).unwrap_or_default();
    let error = serde_json::to_string(error).unwrap_or_default();
    PAGE.replace("__PREFILL__", &prefill).replace("__ERROR__", &error)
}

const PAGE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Luma Arcade</title>
<style>
  html, body { height: 100%; margin: 0; }
  body {
    display: flex; align-items: center; justify-content: center;
    background: #3a6ea5 linear-gradient(180deg, #5a8fd0 0%, #3a6ea5 55%, #2c5d93 100%);
    font: 12px Tahoma, "Segoe UI", sans-serif; color: #000;
  }
  .win { width: 420px; border: 1px solid #0831d9; border-radius: 8px 8px 0 0; background: #ece9d8;
         box-shadow: 0 8px 24px rgba(0,0,0,.35); overflow: hidden; }
  .title { height: 30px; display: flex; align-items: center; padding: 0 10px; gap: 6px; color: #fff;
           font-weight: bold; font-size: 13px; text-shadow: 1px 1px #0f1089;
           background: linear-gradient(180deg, #0997ff 0%, #0053ee 8%, #0050ee 40%, #06f 88%, #003dd7 100%); }
  .body { padding: 18px 18px 14px; }
  h1 { font-size: 15px; margin: 0 0 8px; color: #1f3f8f; }
  p { margin: 0 0 12px; line-height: 1.45; }
  label { display: block; margin-bottom: 4px; }
  input { box-sizing: border-box; width: 100%; padding: 4px 5px; font: inherit;
          border: 1px solid #7f9db9; background: #fff; }
  .row { display: flex; justify-content: flex-end; margin-top: 14px; }
  button { min-width: 75px; padding: 4px 12px; font: inherit; border: 1px solid #003c74; border-radius: 3px;
           background: linear-gradient(180deg, #fff 0%, #ecebe6 86%, #d6d0c5 100%); cursor: pointer; }
  button:focus { outline: 1px dotted #000; outline-offset: -4px; }
  button:disabled { color: #a0a0a0; }
  .error { color: #b00000; margin-top: 10px; min-height: 1.4em; }
</style>
</head>
<body>
  <form class="win" id="f">
    <div class="title">Luma Arcade</div>
    <div class="body">
      <h1>Which Luma Arcade server?</h1>
      <p>Type the address you open Luma Arcade at in a browser. You only need to do this once.</p>
      <label for="server">Server address:</label>
      <input id="server" placeholder="arcade.example.com" autocomplete="url" spellcheck="false" autofocus>
      <div class="error" id="error" role="alert"></div>
      <div class="row"><button id="go" type="submit">Connect</button></div>
    </div>
  </form>
<script>
  const input = document.getElementById("server");
  const button = document.getElementById("go");
  const error = document.getElementById("error");
  input.value = __PREFILL__;
  error.textContent = __ERROR__;
  window.showError = (message) => {
    error.textContent = message;
    button.disabled = false;
    button.textContent = "Connect";
    input.focus();
  };
  document.getElementById("f").addEventListener("submit", (e) => {
    e.preventDefault();
    error.textContent = "";
    button.disabled = true;
    button.textContent = "Checking...";
    window.ipc.postMessage(JSON.stringify({ server: input.value }));
  });
</script>
</body>
</html>
"##;

#[cfg(not(windows))]
pub fn message_box(title: &str, text: &str) {
    let _ = rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error).set_title(title).set_description(text).show();
}

#[cfg(windows)]
pub fn message_box(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, m) = (wide(title), wide(text));
    unsafe {
        MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}
