package dev.veloce.p2p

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

internal class AppPackages(private val context: Context) {
    private val packageManager = context.packageManager

    @Suppress("DEPRECATION")
    fun listInstalledApps(): List<Map<String, String>> {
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
        val folder = File(context.cacheDir, "app-transfers/$packageName/${info.lastUpdateTime}")
        check(folder.isDirectory || folder.mkdirs()) { "Could not prepare an app transfer." }
        val destination = File(folder, filename)
        if (destination.isFile) return destination.absolutePath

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
                val base = entries.singleOrNull { it.name == "base.apk" }
                require(base != null && entries.all {
                    !it.isDirectory && it.name.endsWith(".apk") &&
                        '/' !in it.name && '\\' !in it.name && it.size > 0
                }) { "This is not a supported Veloce app bundle." }

                var remaining = bundle.length()
                for ((index, entry) in entries.withIndex()) {
                    // Bound decompression to the size of the transferred archive.
                    require(entry.size <= remaining) { "This is not a supported Veloce app bundle." }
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
        when (intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                val confirmation = intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)
                if (confirmation != null) {
                    try {
                        context.startActivity(confirmation.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                        return
                    } catch (_: ActivityNotFoundException) {
                        // The device has no available system installer.
                    } catch (_: SecurityException) {
                        // A device policy can block the confirmation activity.
                    }
                }
                val sessionId = intent.getIntExtra(PackageInstaller.EXTRA_SESSION_ID, -1)
                if (sessionId >= 0) {
                    runCatching { context.packageManager.packageInstaller.abandonSession(sessionId) }
                }
                Toast.makeText(context, "Could not open the Android installer.", Toast.LENGTH_LONG).show()
            }
            PackageInstaller.STATUS_SUCCESS ->
                Toast.makeText(context, "App installed", Toast.LENGTH_SHORT).show()
            PackageInstaller.STATUS_FAILURE_ABORTED -> Unit
            else -> {
                val detail = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
                Toast.makeText(context, detail ?: "Android could not install this app.", Toast.LENGTH_LONG).show()
            }
        }
    }
}
