package com.blockstream.glsdk

import kotlin.random.Random
import okio.FileSystem

internal fun withSignerStorage(test: (String) -> Unit) {
    val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "glsdk-signer-${Random.nextLong()}"
    val fileSystem = FileSystem.SYSTEM
    fileSystem.createDirectory(path, mustCreate = true)
    try {
        test(path.toString())
    } finally {
        fileSystem.deleteRecursively(path)
    }
}
