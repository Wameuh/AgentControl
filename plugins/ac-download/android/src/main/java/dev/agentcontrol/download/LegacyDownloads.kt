package dev.agentcontrol.download

import android.content.Context
import android.os.Environment
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong

// Repli API 24-28 : MediaStore.Downloads et le scoped storage n'existent
// pas — on écrit dans le répertoire externe spécifique à l'app
// (Android/data/<pkg>/files/Download/AgentControl), inscriptible sans
// permission, là où pointait l'ancien downloadDir() Tauri. Moins
// visible que le dossier public, mais la fonctionnalité reste entière
// sur les versions encore installables (minSdk 24).
class LegacyDownloads(private val context: Context) : DownloadStore {

  private class Session(val file: File, val out: OutputStream)

  private val sessions = ConcurrentHashMap<Long, Session>()
  private val nextId = AtomicLong(1)

  @Synchronized
  override fun open(rawName: String): Opened {
    val base = context.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
      ?: context.filesDir
    val dir = File(base, "AgentControl")
    if (!dir.isDirectory && !dir.mkdirs()) {
      throw IllegalStateException("cannot create ${dir.path}")
    }
    val file = File(dir, cleanDownloadName(rawName))
    val out = FileOutputStream(file)
    val id = nextId.getAndIncrement()
    sessions[id] = Session(file, out)
    return Opened(id, file.absolutePath)
  }

  @Synchronized
  override fun write(id: Long, data: String): Int {
    val bytes = decodeChunk(data)
    val session = sessions[id]
      ?: throw IllegalStateException("unknown download session $id")
    session.out.write(bytes)
    return bytes.size
  }

  @Synchronized
  override fun close(id: Long): String {
    val session = sessions[id]
      ?: throw IllegalStateException("unknown download session $id")
    try {
      session.out.close()
    } catch (e: Exception) {
      abort(id)
      throw e
    }
    sessions.remove(id)
    return session.file.absolutePath
  }

  @Synchronized
  override fun abort(id: Long) {
    val session = sessions.remove(id) ?: return
    try {
      session.out.close()
    } catch (_: Exception) {
      // La suppression du fichier partiel reste le but principal.
    }
    try {
      session.file.delete()
    } catch (_: Exception) {
      // Fichier partiel orphelin dans le stockage privé de l'app.
    }
  }
}
