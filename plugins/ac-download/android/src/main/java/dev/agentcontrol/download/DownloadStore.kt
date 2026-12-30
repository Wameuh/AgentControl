package dev.agentcontrol.download

import android.util.Base64

// Contrat commun des backends de téléchargement Android : MediaStore
// (API 29+, dossier public Download — scoped storage) et fichiers
// legacy (API 24-28, répertoire externe spécifique à l'app, comme
// l'ancien downloadDir() Tauri). Le frontend ne voit que des tranches
// base64 + un id de session, comme write_download.
interface DownloadStore {
  fun open(rawName: String): Opened
  fun write(id: Long, data: String): Int
  fun close(id: Long): String
  fun abort(id: Long)
}

data class Opened(val id: Long, val path: String)

internal fun cleanDownloadName(raw: String): String {
  val name = raw.substringAfterLast('/').substringAfterLast('\\').trim()
  val cleaned = name.map { c -> if (c < ' ' || c == '\u007F') '_' else c }
    .joinToString("")
  return if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") {
    "download"
  } else {
    cleaned
  }
}

internal fun decodeChunk(data: String): ByteArray = try {
  Base64.decode(data, Base64.NO_WRAP)
} catch (e: IllegalArgumentException) {
  throw IllegalArgumentException("invalid base64 chunk", e)
}
