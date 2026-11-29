package dev.agentcontrol.device

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.SharedPreferences
import android.content.pm.PackageInstaller
import android.os.Build
import org.json.JSONObject

// Store minimal partagé plugin ↔ receiver : le broadcast de statut
// PackageInstaller peut arriver alors que le process a été tué par
// l'install — les statuts survivent dans SharedPreferences et onResume
// les consomme (même filet que le versionCode historique). Chaque
// session a sa propre entrée : recréer une session (récupération d'une
// confirmation perdue) ne laisse pas les broadcasts de l'ancienne
// session polluer le suivi de la nouvelle.
internal object InstallStatusStore {
  const val PREFS_NAME = "agentcontrol_update"
  const val KEY_SESSION_ID = "session_id"
  const val KEY_STATUSES = "session_statuses"
  const val KEY_PENDING_USER_ACTION = "pending_user_action"

  fun prefs(context: Context) =
    context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

  private fun statuses(prefs: SharedPreferences): JSONObject {
    val raw = prefs.getString(KEY_STATUSES, "").orEmpty()
    return try {
      if (raw.isEmpty()) JSONObject() else JSONObject(raw)
    } catch (e: Exception) {
      JSONObject()
    }
  }

  fun record(
    context: Context,
    sessionId: Int,
    status: Int,
    message: String?,
  ) {
    val prefs = prefs(context)
    val map = statuses(prefs)
    map.put(
      sessionId.toString(),
      JSONObject().put("s", status).put("m", message.orEmpty()))
    prefs.edit().putString(KEY_STATUSES, map.toString()).apply()
  }

  // Statut enregistré pour LA session suivie (sessionId < 0 = aucune
  // session commitée pour l'instant → pas de statut consommable).
  fun statusFor(context: Context, sessionId: Int): Pair<Int, String>? {
    if (sessionId < 0) return null
    val entry = statuses(prefs(context))
      .optJSONObject(sessionId.toString()) ?: return null
    val status = entry.optInt("s", Int.MIN_VALUE)
    if (status == Int.MIN_VALUE) return null
    return status to entry.optString("m", "")
  }
}

// Le plugin vivant est prévenu en direct ; sans handler (process
// relancé par le broadcast) les SharedPreferences suffisent.
// pendingUserAction retient l'Intent de confirmation système : un
// startActivity depuis l'arrière-plan peut être bloqué silencieusement
// (restrictions BAL Android 14+) — onResume le relance depuis
// l'activité. Volatile : perdu si le process meurt, d'où la recréation
// de session en repli.
internal object InstallStatusBus {
  @Volatile private var handler: (() -> Unit)? = null
  @Volatile var pendingUserAction: Intent? = null
    private set

  fun setHandler(next: (() -> Unit)?) {
    handler = next
  }

  fun setPendingUserAction(intent: Intent?) {
    pendingUserAction = intent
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
      val userAction = pendingUserActionIntent(intent)
      if (userAction != null) {
        InstallStatusBus.setPendingUserAction(userAction)
        launchUserAction(context, userAction)
      }
    } else {
      InstallStatusBus.setPendingUserAction(null)
    }
    InstallStatusBus.dispatch()
  }

  @Suppress("DEPRECATION")
  private fun pendingUserActionIntent(intent: Intent): Intent? {
    return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
    } else {
      intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)
    }
  }

  private fun launchUserAction(context: Context, userAction: Intent) {
    try {
      context.startActivity(
        Intent(userAction).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    } catch (e: Exception) {
      // L'app peut être considérée background : onResume relancera le
      // flux si l'utilisateur revient sans confirmation.
    }
  }
}
