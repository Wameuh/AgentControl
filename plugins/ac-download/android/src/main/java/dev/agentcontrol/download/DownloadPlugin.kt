package dev.agentcontrol.download

import android.app.Activity
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

// Frontière Kotlin du plugin ac-download : le Rust pilote les sessions
// MediaStore par tranches (même contrat que write_download, mais via
// content:// — scoped storage safe).
@TauriPlugin
class DownloadPlugin(activity: Activity): Plugin(activity) {
  private val store = MediaStoreDownloads(activity)

  @Command
  fun downloadOpen(invoke: Invoke) {
    try {
      val opened = store.open(invoke.getArgs().optString("name", ""))
      val ret = JSObject()
      ret.put("id", opened.id)
      ret.put("path", opened.path)
      invoke.resolve(ret)
    } catch (e: Exception) {
      invoke.reject("downloadOpen: ${e.message}")
    }
  }

  @Command
  fun downloadWrite(invoke: Invoke) {
    try {
      val args = invoke.getArgs()
      val written = store.write(
        args.optLong("id", -1),
        args.optString("data", ""),
      )
      val ret = JSObject()
      ret.put("written", written)
      invoke.resolve(ret)
    } catch (e: Exception) {
      invoke.reject("downloadWrite: ${e.message}")
    }
  }

  @Command
  fun downloadClose(invoke: Invoke) {
    try {
      val path = store.close(invoke.getArgs().optLong("id", -1))
      val ret = JSObject()
      ret.put("path", path)
      invoke.resolve(ret)
    } catch (e: Exception) {
      invoke.reject("downloadClose: ${e.message}")
    }
  }

  @Command
  fun downloadAbort(invoke: Invoke) {
    try {
      store.abort(invoke.getArgs().optLong("id", -1))
      val ret = JSObject()
      ret.put("ok", true)
      invoke.resolve(ret)
    } catch (e: Exception) {
      invoke.reject("downloadAbort: ${e.message}")
    }
  }
}
