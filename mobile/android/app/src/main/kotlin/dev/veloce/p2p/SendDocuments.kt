package dev.veloce.p2p

import android.content.ContentResolver
import android.content.Intent
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns

internal class SendDocuments(private val resolver: ContentResolver) {
    fun describe(data: Intent): List<Map<String, String>> {
        val uris = buildList {
            data.clipData?.let { clip ->
                for (index in 0 until clip.itemCount) {
                    clip.getItemAt(index).uri?.let { add(it) }
                }
            }
            data.data?.let { add(it) }
        }
        return uris.distinct().map { uri ->
            mapOf("uri" to uri.toString(), "name" to displayName(uri))
        }
    }

    fun open(uris: List<String>): List<String> {
        ensureNativeLibrary()
        val references = mutableListOf<String>()
        try {
            for (value in uris) {
                val uri = Uri.parse(value)
                val name = displayName(uri)
                val asset = checkNotNull(resolver.openAssetFileDescriptor(uri, "r")) {
                    "Could not open $name."
                }
                asset.use {
                    // Only trust AssetFileDescriptor.length (exact asset subrange or kernel fstat size).
                    // Virtual/pipe providers return UNKNOWN_LENGTH (-1) and their OpenableColumns.SIZE
                    // hint can be inaccurate, so pass -1 to read to true EOF instead of risking truncation.
                    val length = it.length.takeIf { size -> size >= 0L } ?: -1L
                    val offset = it.startOffset
                    check(offset >= 0L) { "Unsupported offset for $name." }
                    val fd = it.parcelFileDescriptor.detachFd()
                    val id = try {
                        registerDocument(fd, offset, length)
                    } catch (error: UnsatisfiedLinkError) {
                        ParcelFileDescriptor.adoptFd(fd).close()
                        throw IllegalStateException("Could not open the native document reader.", error)
                    }
                    check(id > 0L) { "Could not register $name for transfer." }
                    references.add("veloce-document:$id/$name")
                }
            }
            return references
        } catch (error: Exception) {
            release(references)
            throw error
        }
    }

    fun release(references: List<String>) {
        for (reference in references) {
            reference.removePrefix("veloce-document:").substringBefore('/').toLongOrNull()
                ?.let { releaseDocument(it) }
        }
    }

    private fun displayName(uri: Uri): String {
        resolver.query(
            uri,
            arrayOf(OpenableColumns.DISPLAY_NAME),
            null,
            null,
            null,
        )?.use { cursor ->
            if (cursor.moveToFirst()) {
                val nameColumn = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                val name = if (nameColumn >= 0) cursor.getString(nameColumn) else null
                return name?.takeIf { it.isNotBlank() } ?: "file"
            }
        }
        return "file"
    }

    private fun ensureNativeLibrary() {
        try {
            System.loadLibrary("core_mobile_ffi")
        } catch (error: UnsatisfiedLinkError) {
            throw IllegalStateException("Could not load the native document reader.", error)
        }
    }

    private external fun registerDocument(fd: Int, offset: Long, length: Long): Long
    private external fun releaseDocument(id: Long)
}
