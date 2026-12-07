package dev.veloce.p2p

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInstaller
import android.net.Uri
import android.os.Build
import android.widget.Toast
import java.io.File
import java.io.InputStream
import java.util.zip.Deflater
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import java.util.zip.ZipOutputStream

private const val APK_COPY_BUFFER_SIZE = 256 * 1024
private const val MAX_BUNDLE_ENTRIES = 256
private const val MAX_BUNDLE_UNCOMPRESSED_BYTES = 4L * 1024L * 1024L * 1024L
private const val APP_CACHE_MAX_BYTES = 256L * 1024L * 1024L
private const val APP_CACHE_RECENT_PROTECT_MS = 10L * 60L * 1000L
private const val APP_CACHE_STALE_AGE_MS = 60L * 60L * 1000L
private const val INSTALL_CHANNEL_ID = "veloce_app_installs"
private const val INSTALL_NOTIFICATION_BASE_ID = 42000

internal class AppPackages(private val context: Context) {
    private val packageManager = context.packageManager

    @Suppress("DEPRECATION")
    fun listInstalledApps(): List<Map<String, String>> {
        runCatching { pruneCache() }
        val launcher = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
        return packageManager.queryIntentActivities(launcher, 0)
            .map { it.activityInfo.applicationInfo }
            .distinctBy { it.packageName }
            .filter { app ->
                app.flags and ApplicationInfo.FLAG_SYSTEM == 0 ||
                    app.flags and ApplicationInfo.FLAG_UPDATED_SYSTEM_APP != 0
            }
            .map { app ->
                mapOf(
                    "packageName" to app.packageName,
                    "label" to app.loadLabel(packageManager).toString(),
                )
            }
    }

    @Suppress("DEPRECATION")
    fun prepareApp(packageName: String): String {
        val info = packageManager.getPackageInfo(packageName, 0)
        val app = requireNotNull(info.applicationInfo) { "This app is no longer installed." }
        val baseApk = File(app.sourceDir)
        val splits = app.splitSourceDirs.orEmpty().sorted().map(::File)
        val extension = if (splits.isEmpty()) "apk" else "apks"
        val label = app.loadLabel(packageManager).toString()
            .replace(Regex("[^\\p{L}\\p{N} _.-]"), "_").take(48).trim(' ', '.')
        val identifier = packageName.takeLast(48)
        val filename = if (label.isEmpty()) "$identifier.$extension" else "$label - $identifier.$extension"
        val packageRoot = File(context.cacheDir, "app-transfers/$packageName")
        val versionName = info.lastUpdateTime.toString()
        val folder = File(packageRoot, versionName)

        // Remove superseded cached versions of this package before staging.
        packageRoot.listFiles()?.forEach { child ->
            if (child.name != versionName) {
                child.deleteRecursively()
            }
        }
        runCatching { pruneCache(keepPackage = packageName) }

        check(folder.isDirectory || folder.mkdirs()) { "Could not prepare an app transfer." }
        val destination = File(folder, filename)
        if (destination.isFile) {
            destination.setLastModified(System.currentTimeMillis())
            return destination.absolutePath
        }

        val temporary = File.createTempFile("package-", ".tmp", folder)
        try {
            if (splits.isEmpty()) {
                baseApk.copyTo(temporary, overwrite = true, bufferSize = APK_COPY_BUFFER_SIZE)
            } else {
                ZipOutputStream(temporary.outputStream().buffered()).use { archive ->
                    // The APKs are already compressed. Keep the archive close to their combined size.
                    archive.setLevel(Deflater.NO_COMPRESSION)
                    (listOf(baseApk) + splits).forEachIndexed { index, apk ->
                        val name = if (index == 0) "base.apk" else "split-$index.apk"
                        archive.putNextEntry(ZipEntry(name))
                        apk.inputStream().use { it.copyTo(archive, APK_COPY_BUFFER_SIZE) }
                        archive.closeEntry()
                    }
                }
            }
            check(temporary.renameTo(destination)) { "Could not save the app package." }
            return destination.absolutePath
        } finally {
            temporary.delete()
        }
    }

    private fun pruneCache(keepPackage: String? = null) {
        val root = File(context.cacheDir, "app-transfers")
        if (!root.isDirectory) return
        val now = System.currentTimeMillis()
        val entries = mutableListOf<Triple<File, Long, Long>>()
        var totalSize = 0L

        for (pkgDir in root.listFiles().orEmpty()) {
            if (!pkgDir.isDirectory) {
                pkgDir.delete()
                continue
            }
            val files = pkgDir.walkTopDown().filter { it.isFile }.toList()
            if (files.isEmpty()) {
                if (pkgDir.name != keepPackage) pkgDir.deleteRecursively()
                continue
            }
            val size = files.sumOf { it.length() }
            val latestModified = files.maxOf { it.lastModified() }
            if (pkgDir.name != keepPackage && now - latestModified > APP_CACHE_STALE_AGE_MS) {
                pkgDir.deleteRecursively()
                continue
            }
            totalSize += size
            entries.add(Triple(pkgDir, size, latestModified))
        }

        if (totalSize <= APP_CACHE_MAX_BYTES) return
        for ((pkgDir, size, latestModified) in entries.sortedBy { it.third }) {
            if (totalSize <= APP_CACHE_MAX_BYTES) break
            if (pkgDir.name == keepPackage) continue
            // Never delete an app staged within the last 10 minutes (may be mid-transfer).
            if (now - latestModified < APP_CACHE_RECENT_PROTECT_MS) continue
            if (pkgDir.deleteRecursively()) {
                totalSize -= size
            }
        }
    }

    fun install(source: String, isBundle: Boolean) {
        val installer = packageManager.packageInstaller
        val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            params.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_REQUIRED)
        }
        val sessionId = installer.createSession(params)
        try {
            installer.openSession(sessionId).use { session ->
                if (isBundle) {
                    writeBundle(session, source)
                } else {
                    openPackage(source).use { input ->
                        writeApk(session, "base.apk", input)
                    }
                }
                val callback = PendingIntent.getBroadcast(
                    context,
                    sessionId,
                    Intent(context, AppInstallResultReceiver::class.java),
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE,
                )
                try {
                    session.commit(callback.intentSender)
                } catch (error: Exception) {
                    callback.cancel()
                    throw error
                }
            }
        } catch (error: Exception) {
            runCatching { installer.abandonSession(sessionId) }
            throw error
        }
    }

    private fun openPackage(source: String): InputStream =
        if (source.startsWith("content://")) {
            checkNotNull(context.contentResolver.openInputStream(Uri.parse(source))) {
                "The received package could not be opened."
            }
        } else {
            File(source).inputStream()
        }

    private fun writeBundle(session: PackageInstaller.Session, source: String) {
        val temporary = if (source.startsWith("content://")) {
            File.createTempFile("install-", ".apks", context.cacheDir)
        } else {
            null
        }
        val bundle = temporary ?: File(source)
        try {
            if (temporary != null) {
                openPackage(source).use { input ->
                    temporary.outputStream().use { output -> input.copyTo(output, APK_COPY_BUFFER_SIZE) }
                }
            }
            ZipFile(bundle).use { archive ->
                val entries = archive.entries().toList()
                require(entries.isNotEmpty() && entries.size <= MAX_BUNDLE_ENTRIES) {
                    "This is not a supported app bundle."
                }
                val base = entries.singleOrNull { it.name == "base.apk" }
                require(base != null && entries.all {
                    !it.isDirectory && it.name.endsWith(".apk") &&
                        '/' !in it.name && '\\' !in it.name && it.size > 0
                }) { "This is not a supported app bundle." }

                // Allow both Veloce's uncompressed .apks and standard DEFLATE-compressed .apks
                // bundles while strictly defending against zip bombs.
                val maxUncompressedBytes = maxOf(
                    bundle.length().coerceAtMost(Long.MAX_VALUE / 8L) * 8L,
                    64L * 1024L * 1024L,
                ).coerceAtMost(MAX_BUNDLE_UNCOMPRESSED_BYTES)
                var remaining = maxUncompressedBytes
                for ((index, entry) in entries.withIndex()) {
                    require(entry.size <= remaining) { "This app bundle exceeds safe size limits." }
                    remaining -= entry.size
                    val name = if (entry == base) "base.apk" else "split-$index.apk"
                    archive.getInputStream(entry).use { input ->
                        writeApk(session, name, input, entry.size)
                    }
                }
            }
        } finally {
            temporary?.delete()
        }
    }

    private fun writeApk(
        session: PackageInstaller.Session,
        name: String,
        input: InputStream,
        size: Long = -1,
    ) {
        session.openWrite(name, 0, size).use { output ->
            if (size < 0) {
                input.copyTo(output, APK_COPY_BUFFER_SIZE)
            } else {
                val buffer = ByteArray(APK_COPY_BUFFER_SIZE)
                var remaining = size
                while (remaining > 0) {
                    val count = input.read(buffer, 0, minOf(remaining, buffer.size.toLong()).toInt())
                    check(count > 0) { "The app bundle is incomplete." }
                    output.write(buffer, 0, count)
                    remaining -= count
                }
                check(input.read() == -1) { "The app bundle contains an invalid APK size." }
            }
            session.fsync(output)
        }
    }
}

class AppInstallResultReceiver : BroadcastReceiver() {
    @Suppress("DEPRECATION")
    override fun onReceive(context: Context, intent: Intent) {
        val sessionId = intent.getIntExtra(PackageInstaller.EXTRA_SESSION_ID, -1)
        val notificationId = INSTALL_NOTIFICATION_BASE_ID + (sessionId.coerceAtLeast(0) % 1000)
        val notificationManager =
            context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager

        when (intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                val confirmation = intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)
                if (confirmation != null) {
                    val launchIntent = Intent(confirmation).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    if (MainActivity.isForeground) {
                        try {
                            context.startActivity(launchIntent)
                            return
                        } catch (_: ActivityNotFoundException) {
                            // The device has no available system installer.
                        } catch (_: SecurityException) {
                            if (postConfirmationNotification(context, notificationManager, notificationId, launchIntent)) {
                                return
                            }
                        }
                    } else if (postConfirmationNotification(context, notificationManager, notificationId, launchIntent)) {
                        // On Android 14/15, Background Activity Launch restrictions can silently
                        // drop startActivity() from a BroadcastReceiver when backgrounded.
                        return
                    } else {
                        try {
                            context.startActivity(launchIntent)
                            return
                        } catch (_: ActivityNotFoundException) {
                            // The device has no available system installer.
                        } catch (_: SecurityException) {
                            // Blocked by Background Activity Launch or device policy.
                        }
                    }
                }
                if (sessionId >= 0) {
                    runCatching { context.packageManager.packageInstaller.abandonSession(sessionId) }
                }
                Toast.makeText(context, "Could not open the Android installer.", Toast.LENGTH_LONG).show()
            }
            PackageInstaller.STATUS_SUCCESS -> {
                notificationManager?.cancel(notificationId)
                Toast.makeText(context, "App installed", Toast.LENGTH_SHORT).show()
            }
            PackageInstaller.STATUS_FAILURE_ABORTED -> {
                notificationManager?.cancel(notificationId)
            }
            else -> {
                notificationManager?.cancel(notificationId)
                val detail = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
                Toast.makeText(context, detail ?: "Android could not install this app.", Toast.LENGTH_LONG).show()
            }
        }
    }

    private fun postConfirmationNotification(
        context: Context,
        manager: NotificationManager?,
        notificationId: Int,
        confirmation: Intent,
    ): Boolean {
        if (manager == null) return false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N && !manager.areNotificationsEnabled()) {
            return false
        }
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                val channel = NotificationChannel(
                    INSTALL_CHANNEL_ID,
                    "App Installations",
                    NotificationManager.IMPORTANCE_HIGH,
                ).apply {
                    description = "Confirm received Android app installations"
                }
                manager.createNotificationChannel(channel)
            }
            val pending = PendingIntent.getActivity(
                context,
                notificationId,
                confirmation,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                Notification.Builder(context, INSTALL_CHANNEL_ID)
            } else {
                @Suppress("DEPRECATION")
                Notification.Builder(context)
            }
            val notification = builder
                .setContentTitle("Ready to install app")
                .setContentText("Tap to open the Android installer and confirm.")
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setAutoCancel(true)
                .setContentIntent(pending)
                .build()
            manager.notify(notificationId, notification)
            true
        } catch (_: Exception) {
            false
        }
    }
}
