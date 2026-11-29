package dev.agentcontrol.device

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build

// Store minimal partagé plugin ↔ receiver : le broadcast de statut
// PackageInstaller peut arriver alors que le process a été tué par
// l'install — les clés survivent dans SharedPreferences et onResume les
// consomme (même filet que le versionCode historique).
internal object InstallStatusStore {
  const val PREFS_NAME = "agentcontrol_update"
  const val KEY_SESSION_ID = "session_id"
  const val KEY_STATUS_SESSION_ID = "status_session_id"
  const val KEY_STATUS = "session_status"
  const val KEY_STATUS_MESSAGE = "session_message"
  const val KEY_PENDING_USER_ACTION = "pending_user_action"

  fun prefs(context: Context) =
    context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

  fun record(
    context: Context,
    sessionId: Int,
    status: Int,
    message: String?,
  ) {
    prefs(context).edit()
      .putInt(KEY_STATUS_SESSION_ID, sessionId)
      .putInt(KEY_STATUS, status)
      .putString(KEY_STATUS_MESSAGE, message.orEmpty())
      .apply()
  }
}

// Le plugin vivant est prévenu en direct ; sans handler (process
// relancé par le broadcast) les SharedPreferences suffisent.
internal object InstallStatusBus {
  @Volatile private var handler: (() -> Unit)? = null

  fun setHandler(next: (() -> Unit)?) {
    handler = next
  }

  fun dispatch() {
    try {
      handler?.invoke()
    } catch (_: Exception) {
      // Le statut reste persisté : onResume le consommera.
    }
  }
}

class InstallStatusReceiver : BroadcastReceiver() {
  @Suppress("DEPRECATION")
  override fun onReceive(context: Context, intent: Intent) {
    val status = intent.getIntExtra(
      PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)
    val sessionId = intent.getIntExtra(PackageInstaller.EXTRA_SESSION_ID, -1)
    val message = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
    InstallStatusStore.record(context, sessionId, status, message)
    if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
      launchUserAction(context, intent)
    }
    InstallStatusBus.dispatch()
  }

  @Suppress("DEPRECATION")
  private fun launchUserAction(context: Context, intent: Intent) {
    val userAction = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
    } else {
      intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)
    } ?: return
    try {
      context.startActivity(
        userAction.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    } catch (e: Exception) {
      // L'app peut être considérée background : onResume relancera le
      // flux si l'utilisateur revient sans confirmation.
    }
  }
}
