package com.blockstream.glsdk

import androidx.test.platform.app.InstrumentationRegistry
import org.junit.rules.TemporaryFolder

internal fun signerTestStorage(): TemporaryFolder = TemporaryFolder.builder()
    .parentFolder(InstrumentationRegistry.getInstrumentation().targetContext.filesDir)
    .assureDeletion()
    .build()

internal fun TemporaryFolder.signerConfig(): Config = Config().withSignerConfig(
    SignerConfig(StateSignatureMode.HARD, root.absolutePath),
)
