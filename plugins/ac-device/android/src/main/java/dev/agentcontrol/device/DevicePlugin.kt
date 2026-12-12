package dev.agentcontrol.device

import android.app.Activity
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.webkit.WebView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.FileProvider
import androidx.core.view.WindowCompat
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.security.MessageDigest

// Verdict « update in-place possible ? » pour l'APK installé : Android
// n'accepte un update que si la signature est identique — un appareil
// encore sur un build debug-signé (rc pré-keystore CI ou build --debug)
// ne peut PAS upgrader : la seule voie est uninstall → perte des accès
// (Keystore non exportables) → re-pairing QR. Le client interroge ce
// verdict AVANT de proposer le téléchargement de l'APK release.
//
// `expected` (arg JSON, injecté au build via AGENTCONTROL_ANDROID_CERT_SHA256
// → cargo:rustc-env → app_signing) = empreinte SHA-256 du certificat
// signataire de la release. Vide (build hors CI / dev local) → le
// verdict se limite à FLAG_DEBUGGABLE.
@TauriPlugin
class DevicePlugin(private val activity: Activity): Plugin(activity) {

  companion object {
    private const val NOTIFICATION_ID = 3751
    private const val NOTIFICATION_CHANNEL = "agentcontrol-updates"
    private const val PENDING_INTENT_REQUEST = 3751
    private const val PENDING_TTL_MS = 24L * 60 * 60 * 1000
    private const val LAUNCH_CHECK_MS = 4000L
    private const val INSTALL_STATUS_ACTION =
      "dev.agentcontrol.device.INSTALL_STATUS"
    private const val INSTALL_MODE_PACKAGE_INSTALLER = "package_installer"
    private const val INSTALL_MODE_VIEW_INTENT = "view_intent"
  }

  override fun load(webView: WebView) {
    InstallStatusBus.setHandler { handleBroadcastInstallStatus() }
  }

  @Deprecated("Deprecated in base Plugin")
  override fun onDestroy() {
    InstallStatusBus.setHandler(null)
  }

  // État du cycle d'install : l'APK reste dans le cache privé entre les
  // tentatives (le chemin est persisté dans SharedPreferences pour
  // survivre à un kill du process pendant que l'installeur est ouvert).
  @Volatile private var resumed = false
  @Volatile private var installLaunched = false
  @Volatile private var installSawPause = false
  @Volatile private var installPreparing = false
  @Volatile private var installMode = ""
  private val mainHandler = Handler(Looper.getMainLooper())
  private val launchCheck = Runnable {
    if (installLaunched && installMode == INSTALL_MODE_VIEW_INTENT &&
        resumed && !installSawPause) {
      clearPending()
      triggerState("launch_blocked")
    }
  }

  // SHA-256 du certificat signataire de CETTE app, hex continu
  // minuscules — même format que l'EXPECTED calculé par build.yml
  // (keytool/apksigner, sans deux-points) pour que la comparaison
  // avec `expected` soit directe. API 28+ lit
  // signingInfo.apkContentsSigners ; en dessous GET_SIGNATURES
  // (déprécié mais seul disponible — minSdk 24). L'overload int de
  // getPackageInfo est déprécié depuis API 33 (PackageInfoFlags) mais
  // reste fonctionnel — plus simple que de dupliquer par niveau.
  @Suppress("DEPRECATION")
  private fun signerSha256(): String? {
    val pm = activity.packageManager
    val pi = if (Build.VERSION.SDK_INT >= 28) {
      pm.getPackageInfo(
        activity.packageName, PackageManager.GET_SIGNING_CERTIFICATES)
    } else {
      pm.getPackageInfo(activity.packageName, PackageManager.GET_SIGNATURES)
    }
    val cert = if (Build.VERSION.SDK_INT >= 28) {
      // signingInfo couvre les schémas v2/v3 ; repli signatures (v1)
      // si le package n'expose pas de signingInfo.
      pi.signingInfo?.apkContentsSigners?.firstOrNull()
        ?: pi.signatures?.firstOrNull()
    } else {
      pi.signatures?.firstOrNull()
    } ?: return null
    // Signature (pas X509Certificate) : toByteArray() = DER du
    // certificat — mêmes octets que keytool/apksigner → même empreinte.
    val md = MessageDigest.getInstance("SHA-256").digest(cert.toByteArray())
    return md.joinToString("") { "%02x".format(it) }
  }

  private fun verdict(debuggable: Boolean, signer: String?, expected: String): String {
    // Tout build --debug est de toute façon incompatible avec les APK
    // release (signature debug ≠ upload keystore) — verdict direct.
    if (debuggable) return "impossible"
    if (expected.isBlank() || signer == null) return "unknown"
    return if (signer.equals(expected, ignoreCase = true)) "ok" else "impossible"
  }

  // Barres système lisibles dans les deux thèmes (Y4) : `light` (arg
  // JSON) vient d'`applyTheme` côté webview — true = icônes sombres sur
  // barre d'état ET barre de navigation (thème clair), false = claires.
  // WindowInsetsControllerCompat exige le thread UI.
  @Command
  fun setSystemBars(invoke: Invoke) {
    try {
      val light = invoke.getArgs().optBoolean("light", false)
      activity.runOnUiThread {
        val c = WindowCompat.getInsetsController(
          activity.window, activity.window.decorView)
        c.isAppearanceLightStatusBars = light
        c.isAppearanceLightNavigationBars = light
      }
      invoke.resolve()
    } catch (e: Exception) {
      invoke.reject("setSystemBars: ${e.message}")
    }
  }

  @Command
  fun signingInfo(invoke: Invoke) {
    try {
      val ret = JSObject()
      ret.put("platform", "android")
      val debuggable =
        (activity.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0
      val signer = signerSha256() ?: ""
      val expected = invoke.getArgs().optString("expected", "")
      ret.put("debuggable", debuggable)
      ret.put("signer_sha256", signer)
      ret.put("release_cert_sha256", expected)
      ret.put("update_in_place", verdict(debuggable, signer.ifEmpty { null }, expected))
      invoke.resolve(ret)
    } catch (e: Exception) {
      invoke.reject("signingInfo: ${e.message}")
    }
  }

  // Update APK : `path` = APK déjà téléchargé dans
  // <cache>/agentcontrol-update/ et vérifié côté Rust (SHA256SUMS signé
  // minisign + sha256, I1 — update_client). Sur API 31+ une session
  // PackageInstaller demande USER_ACTION_NOT_REQUIRED : après le premier
  // grant « apps inconnues » l'update self-install ne redemande rien
  // (UPDATE_PACKAGES_WITHOUT_USER_ACTION, permission normale). Le
  // statut session (InstallStatusReceiver) remplace l'heuristique
  // versionCode ; si le système exige encore une action, son
  // PendingIntent ouvre la confirmation — même issue que l'ancien flux
  // ACTION_VIEW, qui reste le repli <31 / en cas d'échec de session.
  // L'installeur ne part que si l'activité est resumed : sinon l'APK est
  // armé en SharedPreferences + notification PendingIntent ; onResume
  // reprend (permission accordée → install, sinon réglages une fois).
  @Command
  fun installApk(invoke: Invoke) {
    try {
      val args = invoke.getArgs()
      val path = args.optString("path", "")
      val title = args.optString("notify_title", "")
      val text = args.optString("notify_text", "")
      val file = validApkFile(path)
      if (file == null) {
        invoke.reject("installApk: invalid apk path")
        return
      }
      // Single-flight : une copie/commit est déjà en cours (callback
      // pas encore revenu) — refuser plutôt que créer une 2e session.
      if (installPreparing) {
        invoke.reject("installApk: install already in progress")
        return
      }
      armPending(file, title, text)
      if (!canInstallPackages()) {
        if (isForeground()) {
          updatePrefs().edit().putBoolean("permission_prompted", true).apply()
          openUnknownSourcesSettings()
        } else {
          postUpdateNotification(title, text)
        }
        invoke.resolve(statusObject("permission_required"))
        return
      }
      if (!isForeground()) {
        postUpdateNotification(title, text)
        invoke.resolve(statusObject("pending"))
        return
      }
      startInstall(file) { err, mode, sessionId ->
        if (err == null) {
          if (mode == INSTALL_MODE_VIEW_INTENT && !isForeground()) {
            // Repli VIEW non lancé (retour arrière-plan pendant la
            // copie) : l'APK reste armé — notification + onResume.
            postUpdateNotification(title, text)
            invoke.resolve(statusObject("pending"))
            return@startInstall
          }
          // Un statut précoce (échec/PENDING_USER_ACTION) a pu être
          // consommé par markLaunched : l'événement update_install_state
          // correspondant est déjà parti — la réponse « launched » reste
          // exacte côté protocole (le flux install est engagé).
          markLaunched(mode, sessionId)
          // Session commitée alors que l'app est repartie au second
          // plan : une confirmation système peut être requise — la
          // notification garde un chemin de reprise visible (sauf si un
          // statut précoce vient de solder le pending).
          if (!isForeground() && updatePrefs()
              .getString("apk_path", "").orEmpty().isNotEmpty()) {
            postUpdateNotification(title, text)
          }
          invoke.resolve(statusObject("launched", mode))
        } else {
          clearPending()
          invoke.reject("installApk: $err")
        }
      }
    } catch (e: Exception) {
      invoke.reject("installApk: ${e.message}")
    }
  }

  override fun onResume(appCompatActivity: AppCompatActivity) {
    super.onResume(appCompatActivity)
    resumed = true
    try {
      handlePendingResume()
    } catch (e: Exception) {
      triggerState("error", "resume: ${e.message}")
    }
  }

  override fun onPause(appCompatActivity: AppCompatActivity) {
    super.onPause(appCompatActivity)
    resumed = false
    if (installLaunched) installSawPause = true
  }

  // Reprise au premier plan : install déjà lancée → le versionCode dit si
  // l'APK a été remplacé ; install armée mais pas lancée → permission ou
  // installeur selon l'état courant.
  private fun handlePendingResume() {
    val prefs = updatePrefs()
    val apkPath = prefs.getString("apk_path", "").orEmpty()
    if (apkPath.isEmpty()) return
    // Statut terminal de session PackageInstaller prioritaire : il est
    // exact là où le versionCode reste une heuristique (et couvre le
    // process tué puis relancé par le broadcast). relaunchPendingAction
    // = vrai ici seulement : c'est le seul endroit où l'Intent de
    // confirmation peut être relancé depuis l'activité au premier plan.
    if (handleStoredInstallStatus(relaunchPendingAction = true)) return
    // Copie/commit de session en cours sur ce process : le callback
    // tranchera — ne pas lancer une seconde session pour le même APK.
    if (installPreparing) return
    // Install déjà lancée : le versionCode tranche en filet — pas besoin
    // du fichier (ni du TTL) pour savoir si l'APK a été remplacé.
    if (prefs.getBoolean("launched", false)) {
      val baseline = prefs.getLong("baseline_version_code", -1)
      val current = currentVersionCode()
      val mode = prefs.getString("install_mode", "").orEmpty()
      if (mode == INSTALL_MODE_PACKAGE_INSTALLER) {
        if (baseline >= 0 && current != baseline) {
          validApkFile(apkPath)?.delete()
          clearPending()
          triggerState("installed", installPath = mode)
          return
        }
        // Action utilisateur exigée ou session encore vivante : ne pas
        // conclure « unchanged » pendant que l'installeur attend.
        if (prefs.getBoolean(InstallStatusStore.KEY_PENDING_USER_ACTION, false)) {
          return
        }
        val sessionId = prefs.getInt(InstallStatusStore.KEY_SESSION_ID, -1)
        if (sessionId >= 0 && installSessionExists(sessionId)) return
        clearPending()
        triggerState("unchanged", installPath = mode)
        return
      }
      clearPending()
      if (baseline >= 0 && current != baseline) {
        validApkFile(apkPath)?.delete()
        triggerState("installed", installPath = mode.ifEmpty { null })
      } else {
        triggerState("unchanged", installPath = mode.ifEmpty { null })
      }
      return
    }
    val file = pendingFileOrNull()
    if (file == null) {
      clearPending()
      triggerState("missing")
      return
    }
    if (!canInstallPackages()) {
      if (!prefs.getBoolean("permission_prompted", false)) {
        prefs.edit().putBoolean("permission_prompted", true).apply()
        openUnknownSourcesSettings()
      }
      if (!prefs.getBoolean("resume_notified", false)) {
        prefs.edit().putBoolean("resume_notified", true).apply()
        triggerState("permission_required")
      }
      return
    }
    launchPendingInstall(file)
  }

  private fun updatePrefs() = InstallStatusStore.prefs(activity)

  private fun isUpdateFile(f: File): Boolean {
    return try {
      val root = File(activity.cacheDir, "agentcontrol-update")
        .canonicalFile.toPath()
      f.canonicalFile.toPath().startsWith(root)
    } catch (e: Exception) {
      false
    }
  }

  private fun validApkFile(path: String): File? {
    if (path.isEmpty()) return null
    val f = File(path)
    if (!f.isFile || !f.name.endsWith(".apk", ignoreCase = true) ||
        !isUpdateFile(f)) {
      return null
    }
    return f
  }

  private fun pendingFileOrNull(): File? {
    val prefs = updatePrefs()
    val created = prefs.getLong("created_at", 0)
    if (created > 0 &&
        System.currentTimeMillis() - created > PENDING_TTL_MS) {
      clearPending()
      return null
    }
    return validApkFile(prefs.getString("apk_path", "").orEmpty())
  }

  private fun armPending(file: File, notifyTitle: String, notifyText: String) {
    cancelUpdateNotification()
    updatePrefs().edit()
      .putString("apk_path", file.absolutePath)
      .putString("notify_title", notifyTitle)
      .putString("notify_text", notifyText)
      .putLong("baseline_version_code", currentVersionCode())
      .putLong("created_at", System.currentTimeMillis())
      .putBoolean("launched", false)
      .putBoolean("permission_prompted", false)
      .putBoolean("resume_notified", false)
      .putString("install_mode", "")
      .putBoolean("confirmation_retried", false)
      .putInt(InstallStatusStore.KEY_SESSION_ID, -1)
      .remove(InstallStatusStore.KEY_STATUSES)
      .apply()
    InstallStatusBus.setPendingUserAction(null)
    installLaunched = false
    installSawPause = false
    installPreparing = false
    installMode = ""
    mainHandler.removeCallbacks(launchCheck)
  }

  // Retourne true quand un statut session a déjà été consommé : le
  // broadcast a pu être enregistré par InstallStatusReceiver entre le
  // commit (thread dédié) et l'écriture du sessionId — handleStored
  // le solde tout de suite pour ne pas laisser un échec silencieux
  // jusqu'au prochain onResume.
  private fun markLaunched(mode: String, sessionId: Int = -1): Boolean {
    updatePrefs().edit()
      .putBoolean("launched", true)
      .putString("install_mode", mode)
      .putInt(InstallStatusStore.KEY_SESSION_ID, sessionId)
      .apply()
    installLaunched = true
    installSawPause = false
    installPreparing = false
    installMode = mode
    mainHandler.removeCallbacks(launchCheck)
    mainHandler.postDelayed(launchCheck, LAUNCH_CHECK_MS)
    return handleStoredInstallStatus()
  }

  private fun clearPending() {
    updatePrefs().edit().clear().apply()
    InstallStatusBus.setPendingUserAction(null)
    installLaunched = false
    installSawPause = false
    installPreparing = false
    installMode = ""
    mainHandler.removeCallbacks(launchCheck)
    cancelUpdateNotification()
  }

  // «Foreground» = activité resumed (onResume/onPause tenus par le
  // PluginManager) — pas hasWindowFocus(), à appeler hors thread UI.
  private fun isForeground() = resumed

  @Suppress("DEPRECATION")
  private fun currentVersionCode(): Long {
    val pi = activity.packageManager.getPackageInfo(activity.packageName, 0)
    return if (Build.VERSION.SDK_INT >= 28) {
      pi.longVersionCode
    } else {
      pi.versionCode.toLong()
    }
  }

  private fun canInstallPackages() =
    Build.VERSION.SDK_INT < 26 || activity.packageManager.canRequestPackageInstalls()

  private fun statusObject(status: String, installPath: String? = null): JSObject {
    val ret = JSObject()
    ret.put("status", status)
    if (installPath != null) ret.put("install_path", installPath)
    return ret
  }

  private fun triggerState(
    status: String,
    message: String? = null,
    installPath: String? = null,
  ) {
    triggerStateWhenReady(status, message, installPath, 0)
  }

  // Un process relancé (install réussie → l'APK a remplacé l'app) émet
  // l'état au premier onResume, AVANT que la webview n'ait enregistré
  // son listener — on rejoue tant que personne n'écoute (~10 s max).
  private fun triggerStateWhenReady(
    status: String,
    message: String?,
    installPath: String?,
    attempt: Int,
  ) {
    val ret = JSObject()
    ret.put("status", status)
    if (message != null) ret.put("message", message)
    if (installPath != null) ret.put("install_path", installPath)
    if (hasListener("update_install_state") || attempt >= 20) {
      trigger("update_install_state", ret)
      return
    }
    mainHandler.postDelayed(
      { triggerStateWhenReady(status, message, installPath, attempt + 1) }, 500)
  }

  // Broadcast vivant : pending-user-action est toujours mémorisé pour
  // la reprise ; les échecs sont notifiés tout de suite seulement au
  // premier plan (sinon onResume les reprendra). STATUS_SUCCESS reste
  // persisté : le process meurt avec le remplacement de l'APK et c'est
  // la prochaine ouverture qui doit émettre « installed ».
  private fun handleBroadcastInstallStatus() {
    val sessionId = updatePrefs()
      .getInt(InstallStatusStore.KEY_SESSION_ID, -1)
    val status = InstallStatusStore.statusFor(activity, sessionId)
      ?.first ?: return
    if (status == PackageInstaller.STATUS_SUCCESS) return
    if (status != PackageInstaller.STATUS_PENDING_USER_ACTION &&
        !isForeground()) {
      return
    }
    handleStoredInstallStatus()
  }

  // Consomme le statut session persisté par InstallStatusReceiver pour
  // la session suivie. Retourne true quand un statut la concerne (même
  // pending-user-action : la reprise ne doit pas conclure « unchanged »).
  // relaunchPendingAction = vrai uniquement depuis onResume : c'est le
  // seul moment où l'Intent de confirmation peut être relancé depuis
  // l'activité (le broadcast peut arriver app au second plan et voir
  // son startActivity bloqué silencieusement).
  private fun handleStoredInstallStatus(
    relaunchPendingAction: Boolean = false,
  ): Boolean {
    val prefs = updatePrefs()
    val sessionId = prefs.getInt(InstallStatusStore.KEY_SESSION_ID, -1)
    val stored = InstallStatusStore.statusFor(activity, sessionId)
      ?: return false
    val status = stored.first
    if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
      val already = prefs.getBoolean(
        InstallStatusStore.KEY_PENDING_USER_ACTION, false)
      prefs.edit()
        .putBoolean(InstallStatusStore.KEY_PENDING_USER_ACTION, true)
        .apply()
      if (!already) {
        triggerState("install_path", installPath = "pending_user_action")
      }
      if (relaunchPendingAction) recoverPendingUserAction(prefs)
      return true
    }
    val apkPath = prefs.getString("apk_path", "").orEmpty()
    val mode = prefs.getString("install_mode", "")
      .orEmpty().ifEmpty { INSTALL_MODE_PACKAGE_INSTALLER }
    val message = stored.second
    clearPending()
    when (status) {
      PackageInstaller.STATUS_SUCCESS -> {
        validApkFile(apkPath)?.delete()
        triggerState("installed", installPath = mode)
      }
      PackageInstaller.STATUS_FAILURE_ABORTED -> {
        triggerState("unchanged", installPath = mode)
      }
      else -> {
        val detail = if (message.isEmpty()) "status=$status" else message
        triggerState("error", "package installer $detail", mode)
      }
    }
    return true
  }

  // Confirmation système requise : relance l'Intent conservé par le
  // receiver ; s'il a été perdu (process recréé entre le broadcast et
  // le retour), on recrée la session UNE fois pour en obtenir un
  // nouveau — confirmation_retried borne la boucle. Si même la session
  // recréée perd sa confirmation (seconde mort de process), on
  // abandonne proprement et on retombe sur le flux VIEW : l'installeur
  // système affichera sa propre confirmation — jamais de pending bloqué.
  private fun recoverPendingUserAction(prefs: android.content.SharedPreferences) {
    val action = InstallStatusBus.pendingUserAction
    if (action != null) {
      try {
        activity.startActivity(Intent(action))
      } catch (e: Exception) {
        // Retentative au prochain onResume.
      }
      return
    }
    val apkPath = prefs.getString("apk_path", "").orEmpty()
    val file = validApkFile(apkPath)
    if (file == null) return
    // La vieille session est soldée : la désolidariser des statuts
    // encore en vol (map par sessionId — ses entrées seront ignorées)
    // puis l'abandonner pour ne pas laisser une session pending orpheline.
    val oldId = prefs.getInt(InstallStatusStore.KEY_SESSION_ID, -1)
    updatePrefs().edit()
      .putInt(InstallStatusStore.KEY_SESSION_ID, -1)
      .apply()
    if (oldId >= 0) {
      try {
        activity.packageManager.packageInstaller.abandonSession(oldId)
      } catch (_: Exception) {
      }
    }
    if (!prefs.getBoolean("confirmation_retried", false)) {
      prefs.edit().putBoolean("confirmation_retried", true).apply()
      launchPendingInstall(file)
      return
    }
    // Récupération épuisée : repli VIEW — même permission, même UX
    // que le flux historique, et le versionCode reprend le suivi.
    prefs.edit()
      .putBoolean(InstallStatusStore.KEY_PENDING_USER_ACTION, false)
      .apply()
    InstallStatusBus.setPendingUserAction(null)
    val err = launchInstallIntent(file)
    if (err == null) {
      if (!markLaunched(INSTALL_MODE_VIEW_INTENT, -1)) {
        cancelUpdateNotification()
        triggerState("launched", installPath = INSTALL_MODE_VIEW_INTENT)
      }
    } else {
      clearPending()
      triggerState("error", err)
    }
  }

  private fun installSessionExists(sessionId: Int): Boolean {
    return try {
      activity.packageManager.packageInstaller
        .getSessionInfo(sessionId) != null
    } catch (e: Exception) {
      false
    }
  }

  // Commit une session PackageInstaller pour l'APK déjà vérifié.
  // USER_ACTION_NOT_REQUIRED demande l'absence de dialogue quand les
  // conditions Android 12+ sont remplies (self-update + permission
  // UPDATE_PACKAGES_WITHOUT_USER_ACTION + targetSdk de l'APK assez
  // récent) ; sinon le système répond STATUS_PENDING_USER_ACTION et le
  // receiver ouvre le PendingIntent de confirmation. Retourne le
  // sessionId commité, jette en cas d'échec avant commit (session
  // abandonnée).
  private fun commitPackageInstallerSession(file: File): Int {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) {
      throw IllegalStateException("PackageInstaller session requires API 31")
    }
    val installer = activity.packageManager.packageInstaller
    val params = PackageInstaller.SessionParams(
      PackageInstaller.SessionParams.MODE_FULL_INSTALL)
    params.setAppPackageName(activity.packageName)
    params.setSize(file.length())
    params.setRequireUserAction(
      PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
    val sessionId = installer.createSession(params)
    var session: PackageInstaller.Session? = null
    var committed = false
    try {
      val active = installer.openSession(sessionId)
      session = active
      file.inputStream().use { input ->
        active.openWrite("package", 0, file.length()).use { output ->
          input.copyTo(output)
          active.fsync(output)
        }
      }
      val statusIntent = Intent(activity, InstallStatusReceiver::class.java)
        .setAction(INSTALL_STATUS_ACTION)
      val pending = PendingIntent.getBroadcast(
        activity, sessionId, statusIntent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE)
      active.commit(pending.intentSender)
      committed = true
      return sessionId
    } catch (e: Exception) {
      if (!committed) {
        try {
          installer.abandonSession(sessionId)
        } catch (_: Exception) {
        }
      }
      throw e
    } finally {
      try {
        session?.close()
      } catch (_: Exception) {
      }
    }
  }

  // startActivity exige le thread UI ; le contexte Activity n'a pas besoin
  // de FLAG_ACTIVITY_NEW_TASK (réservé aux contextes non-Activity et
  // source de tâches parasites chez certains OEM). Retourne null si
  // l'intent est parti, sinon la cause de l'échec.
  private fun launchInstallIntent(file: File): String? {
    return try {
      val uri = FileProvider.getUriForFile(
        activity, "${activity.packageName}.acdevice", file)
      val i = Intent(Intent.ACTION_VIEW).apply {
        setDataAndType(uri, "application/vnd.android.package-archive")
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
      }
      activity.startActivity(i)
      null
    } catch (e: ActivityNotFoundException) {
      "no package installer found — ${e.message}"
    } catch (e: Exception) {
      e.message ?: e.toString()
    }
  }

  private fun startInstall(
    file: File,
    onResult: (String?, String, Int) -> Unit,
  ) {
    // Single-flight : tant que le worker n'a pas rendu son callback,
    // onResume/installApk ne doivent pas lancer une seconde session.
    installPreparing = true
    val wrapped = { err: String?, mode: String, sessionId: Int ->
      installPreparing = false
      onResult(err, mode, sessionId)
    }
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
      // Le stream de l'APK dans la session peut peser des dizaines de
      // Mo : hors thread UI, puis retour main pour le callback.
      Thread {
        val sessionId = try {
          commitPackageInstallerSession(file)
        } catch (e: Exception) {
          -1
        }
        activity.runOnUiThread {
          if (sessionId >= 0) {
            wrapped(null, INSTALL_MODE_PACKAGE_INSTALLER, sessionId)
          } else if (resumed) {
            // Session impossible (OEM, APK atypique…) : le flux VIEW
            // historique reste le repli — même permission, même UX.
            wrapped(launchInstallIntent(file), INSTALL_MODE_VIEW_INTENT, -1)
          } else {
            // Retour arrière-plan pendant la copie : un startActivity
            // serait bloqué — l'APK reste armé, onResume relancera.
            wrapped(null, INSTALL_MODE_VIEW_INTENT, -1)
          }
        }
      }.start()
      return
    }
    activity.runOnUiThread {
      if (resumed) {
        wrapped(launchInstallIntent(file), INSTALL_MODE_VIEW_INTENT, -1)
      } else {
        wrapped(null, INSTALL_MODE_VIEW_INTENT, -1)
      }
    }
  }

  // Notification de reprise avec les textes persistés par armPending —
  // le callback de startInstall ne connaît pas les arguments d'origine.
  private fun postStoredUpdateNotification() {
    val p = updatePrefs()
    postUpdateNotification(
      p.getString("notify_title", "").orEmpty(),
      p.getString("notify_text", "").orEmpty())
  }

  private fun launchPendingInstall(file: File) {
    startInstall(file) { err, mode, sessionId ->
      if (err == null) {
        // Repli VIEW non lancé (arrière-plan pendant la copie) : l'APK
        // reste armé — notification + onResume, comme installApk.
        if (mode == INSTALL_MODE_VIEW_INTENT && !isForeground()) {
          postStoredUpdateNotification()
          return@startInstall
        }
        // Statut précoce déjà soldé par markLaunched → ne pas émettre
        // un second « launched » par-dessus l'événement réel.
        val handled = markLaunched(mode, sessionId)
        if (!isForeground()) {
          // Session commitée au second plan : une confirmation système
          // peut être requise — la notification de reprise reste en
          // place (le broadcast pending peut arriver après ce callback).
          if (updatePrefs().getString("apk_path", "")
              .orEmpty().isNotEmpty()) {
            postStoredUpdateNotification()
          }
        } else if (!handled) {
          cancelUpdateNotification()
        }
        if (!handled) {
          triggerState("launched", installPath = mode)
        }
      } else {
        clearPending()
        triggerState("error", err)
      }
    }
  }

  private fun openUnknownSourcesSettings() {
    activity.runOnUiThread {
      try {
        val i = Intent(
          Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
          Uri.parse("package:${activity.packageName}"))
        activity.startActivity(i)
      } catch (e: Exception) {
        triggerState("error", "settings: ${e.message}")
      }
    }
  }

  private fun ensureNotificationChannel() {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
    val nm = activity.getSystemService(NotificationManager::class.java)
    nm.createNotificationChannel(
      NotificationChannel(
        NOTIFICATION_CHANNEL,
        activity.applicationInfo.loadLabel(activity.packageManager).toString(),
        NotificationManager.IMPORTANCE_HIGH))
  }

  // Filet pour le démarrage en arrière-plan : l'APK est déjà vérifié,
  // le PendingIntent rouvre l'app et onResume reprend le flux (permission
  // ou installeur). Sans permission notifications Android 13+, le flag
  // SharedPreferences suffit — l'utilisateur retrouve le flux au retour.
  private fun postUpdateNotification(title: String, text: String) {
    try {
      ensureNotificationChannel()
      val nm = NotificationManagerCompat.from(activity)
      if (!nm.areNotificationsEnabled()) return
      val launch = activity.packageManager
        .getLaunchIntentForPackage(activity.packageName)
        ?: Intent(activity, activity.javaClass)
      launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or
        Intent.FLAG_ACTIVITY_SINGLE_TOP)
      val pi = PendingIntent.getActivity(
        activity, PENDING_INTENT_REQUEST, launch,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
      val appLabel = activity.applicationInfo
        .loadLabel(activity.packageManager).toString()
      val n = NotificationCompat.Builder(activity, NOTIFICATION_CHANNEL)
        .setSmallIcon(
          activity.applicationInfo.icon.takeIf { it != 0 }
            ?: android.R.drawable.ic_dialog_info)
        .setContentTitle(title.ifEmpty { appLabel })
        .setContentText(text.ifEmpty { "Update ready — tap to install" })
        .setContentIntent(pi)
        .setAutoCancel(true)
        .setPriority(NotificationCompat.PRIORITY_HIGH)
        .build()
      nm.notify(NOTIFICATION_ID, n)
    } catch (e: Exception) {
      // La notification est un filet : l'armement SharedPreferences reste
      // fonctionnel même si le canal/icône est indisponible.
    }
  }

  private fun cancelUpdateNotification() {
    NotificationManagerCompat.from(activity).cancel(NOTIFICATION_ID)
  }
}
