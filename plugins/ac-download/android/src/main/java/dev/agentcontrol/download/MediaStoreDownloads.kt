package dev.agentcontrol.download

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.provider.MediaStore
import android.util.Base64
import android.webkit.MimeTypeMap
import java.io.OutputStream
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong

// Téléchargements publics via MediaStore.Downloads : insertion d'une
// entrée IS_PENDING dans Download/AgentControl, écriture par tranches,
// puis publication (IS_PENDING=0) — visible immédiatement dans l'app
// Fichiers, sans MANAGE_EXTERNAL_STORAGE ni chemin /storage direct.
// API 29+ seulement : MediaStore.Downloads n'existe pas avant.
class MediaStoreDownloads(private val context: Context) {

  data class Opened(val id: Long, val path: String)

  private class Session(
    val uri: Uri,
    val out: OutputStream,
    val displayName: String,
  )

  private val sessions = ConcurrentHashMap<Long, Session>()
  private val nextId = AtomicLong(1)

  @Synchronized
  fun open(rawName: String): Opened {
    require(Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
      "MediaStore Downloads requires Android 10+"
    }
    val clean = cleanName(rawName)
    val resolver = context.contentResolver
    val values = ContentValues().apply {
      put(MediaStore.Downloads.DISPLAY_NAME, clean)
      put(MediaStore.Downloads.MIME_TYPE, mimeFor(clean))
      put(
        MediaStore.Downloads.RELATIVE_PATH,
        "${Environment.DIRECTORY_DOWNLOADS}/AgentControl",
      )
      put(MediaStore.Downloads.IS_PENDING, 1)
    }
    val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
      ?: throw IllegalStateException("MediaStore insert failed")
    val displayName = queryDisplayName(uri) ?: clean
    val pfd = try {
      resolver.openFileDescriptor(uri, "w")
    } catch (e: Exception) {
      resolver.delete(uri, null, null)
      throw e
    } ?: run {
      resolver.delete(uri, null, null)
      throw IllegalStateException("MediaStore open failed")
    }
    val id = nextId.getAndIncrement()
    sessions[id] = Session(uri, ParcelFileDescriptor.AutoCloseOutputStream(pfd), displayName)
    return Opened(id, displayPath(displayName))
  }

  @Synchronized
  fun write(id: Long, data: String): Int {
    val bytes = try {
      Base64.decode(data, Base64.NO_WRAP)
    } catch (e: IllegalArgumentException) {
      throw IllegalArgumentException("invalid base64 chunk", e)
    }
    val session = sessions[id]
      ?: throw IllegalStateException("unknown download session $id")
    session.out.write(bytes)
    return bytes.size
  }

  @Synchronized
  fun close(id: Long): String {
    val session = sessions[id]
      ?: throw IllegalStateException("unknown download session $id")
    try {
      session.out.close()
    } catch (e: Exception) {
      abort(id)
      throw e
    }
    val values = ContentValues().apply {
      put(MediaStore.Downloads.IS_PENDING, 0)
    }
    val updated = try {
      context.contentResolver.update(session.uri, values, null, null)
    } catch (e: Exception) {
      abort(id)
      throw e
    }
    if (updated == 0) {
      abort(id)
      throw IllegalStateException("MediaStore finalize failed")
    }
    sessions.remove(id)
    return displayPath(session.displayName)
  }

  @Synchronized
  fun abort(id: Long) {
    val session = sessions.remove(id) ?: return
    try {
      session.out.close()
    } catch (_: Exception) {
      // La suppression de l'entrée pending reste le but principal.
    }
    try {
      context.contentResolver.delete(session.uri, null, null)
    } catch (_: Exception) {
      // Entrée pending orpheline : invisible pour l'utilisateur, le
      // prochain open ne la ressuscite pas.
    }
  }

  private fun queryDisplayName(uri: Uri): String? {
    val projection = arrayOf(MediaStore.Downloads.DISPLAY_NAME)
    context.contentResolver.query(uri, projection, null, null, null)?.use { c ->
      return if (c.moveToFirst()) c.getString(0) else null
    }
    return null
  }

  private fun displayPath(displayName: String) =
    "${Environment.DIRECTORY_DOWNLOADS}/AgentControl/$displayName"

  private fun cleanName(raw: String): String {
    val name = raw.substringAfterLast('/').substringAfterLast('\\').trim()
    val cleaned = name.map { c -> if (c < ' ' || c == '\u007F') '_' else c }
      .joinToString("")
    return if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") {
      "download"
    } else {
      cleaned
    }
  }

  private fun mimeFor(name: String): String {
    val ext = name.substringAfterLast('.', "").lowercase()
    return if (ext.isEmpty()) {
      "application/octet-stream"
    } else {
      MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
        ?: "application/octet-stream"
    }
  }
}
