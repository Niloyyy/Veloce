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
            mapOf("uri" to uri.toString(), "name" to details(uri).first)
        }
    }

    fun open(uris: List<String>): List<String> {
        ensureNativeLibrary()
        val references = mutableListOf<String>()
        try {
            for (value in uris) {
                val uri = Uri.parse(value)
                val (name, reportedSize) = details(uri)
                val asset = checkNotNull(resolver.openAssetFileDescriptor(uri, "r")) {
                    "Could not open $name."
                }
                asset.use {
                    val length = it.length.takeIf { size -> size >= 0 } ?: reportedSize
                    val offset = it.startOffset
                    val fd = it.parcelFileDescriptor.detachFd()
                    val id = try {
                        registerDocument(fd, offset, length)
                    } catch (error: UnsatisfiedLinkError) {
                        ParcelFileDescriptor.adoptFd(fd).close()
                        throw IllegalStateException("Could not open the native document reader.", error)
                    }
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

    private fun details(uri: Uri): Pair<String, Long> {
        resolver.query(
            uri,
            arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
            null,
            null,
            null,
        )?.use { cursor ->
            if (cursor.moveToFirst()) {
                val nameColumn = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                val sizeColumn = cursor.getColumnIndex(OpenableColumns.SIZE)
                val name = if (nameColumn >= 0) cursor.getString(nameColumn) else null
                val size = if (sizeColumn >= 0 && !cursor.isNull(sizeColumn)) cursor.getLong(sizeColumn) else -1
                return (name?.takeIf { it.isNotBlank() } ?: "file") to size
            }
        }
        return "file" to -1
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
