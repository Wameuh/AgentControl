package dev.agentcontrol.download

import android.app.Activity
import android.os.Build
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

// Frontière Kotlin du plugin ac-download : le Rust pilote les sessions
// de téléchargement par tranches (même contrat que write_download).
// API 29+ → MediaStore.Downloads (dossier public, scoped storage) ;
// API 24-28 → LegacyDownloads (répertoire externe de l'app, pas de
// scoped storage) — minSdk 24 reste supporté sans régression.
@TauriPlugin
class DownloadPlugin(activity: Activity): Plugin(activity) {
  private val store: DownloadStore = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
    MediaStoreDownloads(activity)
  } else {
    LegacyDownloads(activity)
  }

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
