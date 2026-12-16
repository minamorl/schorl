package dev.minamorl.schorl.quest

import android.content.Context
import android.security.KeyChain
import java.net.Socket
import java.security.KeyStore
import java.security.Principal
import java.security.PrivateKey
import java.security.cert.X509Certificate
import javax.net.ssl.SSLContext
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509KeyManager

/** The selected Android KeyChain identity must include the dedicated Schorl CA. */
internal object LanTls {
    fun context(context: Context, alias: String): SSLContext? {
        val key = KeyChain.getPrivateKey(context, alias) ?: return null
        val chain = KeyChain.getCertificateChain(context, alias) ?: return null
        val ca = chain.lastOrNull() ?: return null
        if (chain.size < 2 || ca.basicConstraints < 0 || ca.subjectX500Principal != ca.issuerX500Principal) {
            return null
        }
        ca.verify(ca.publicKey)
        val anchors = KeyStore.getInstance(KeyStore.getDefaultType()).apply {
            load(null, null)
            setCertificateEntry("schorl-ca", ca)
        }
        val peers = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm()).apply {
            init(anchors)
        }
        return SSLContext.getInstance("TLS").apply {
            init(arrayOf(ClientIdentity(alias, key, chain)), peers.trustManagers, null)
        }
    }

    private class ClientIdentity(
        private val alias: String,
        private val key: PrivateKey,
        private val chain: Array<X509Certificate>
    ) : X509KeyManager {
        override fun getClientAliases(keyType: String?, issuers: Array<out Principal>?): Array<String>? {
            if (keyType?.substringBefore('_') != key.algorithm) return null
            if (!issuers.isNullOrEmpty() && chain.none { it.issuerX500Principal in issuers }) return null
            return arrayOf(alias)
        }

        override fun chooseClientAlias(
            keyTypes: Array<out String>?, issuers: Array<out Principal>?, socket: Socket?
        ): String? = keyTypes?.firstNotNullOfOrNull { getClientAliases(it, issuers)?.firstOrNull() }

        override fun getCertificateChain(requested: String?): Array<X509Certificate>? =
            if (requested == alias) chain.clone() else null

        override fun getPrivateKey(requested: String?): PrivateKey? = if (requested == alias) key else null

        override fun getServerAliases(keyType: String?, issuers: Array<out Principal>?): Array<String>? = null

        override fun chooseServerAlias(keyType: String?, issuers: Array<out Principal>?, socket: Socket?): String? = null
    }
}
