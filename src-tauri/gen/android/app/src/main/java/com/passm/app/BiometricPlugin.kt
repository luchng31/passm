package com.passm.app

import android.app.Activity
import android.content.Context
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.core.content.ContextCompat
import androidx.fragment.app.FragmentActivity
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import org.json.JSONArray
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

@TauriPlugin
class BiometricPlugin(private val activity: Activity) : Plugin(activity) {
    private val prefs = activity.getSharedPreferences("passm_biometric", Context.MODE_PRIVATE)
    private val keyStore: KeyStore = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }

    @Command
    fun status(invoke: Invoke) {
        invoke.resolve(statusObject())
    }

    @Command
    fun enable(invoke: Invoke) {
        if (!supported()) {
            invoke.reject("unsupported")
            return
        }
        val array = try {
            invoke.getArgs().optJSONArray("key")
        } catch (_: Exception) {
            null
        }
        if (array == null || array.length() != 32) {
            invoke.reject("invalid_key")
            return
        }
        val vaultKey = ByteArray(32) { array.getInt(it).toByte() }
        val host = activity as? FragmentActivity
        if (host == null) {
            invoke.reject("no_activity")
            return
        }
        val cipher = try {
            encryptCipher()
        } catch (_: Exception) {
            resetKey()
            try {
                encryptCipher()
            } catch (e: Exception) {
                invoke.reject("key_init_failed:${e.message}")
                return
            }
        }
        prompt(host, cipher, object : Outcome {
            override fun success(authorized: Cipher) {
                try {
                    val ciphertext = authorized.doFinal(vaultKey)
                    val blob = authorized.iv + ciphertext
                    prefs.edit()
                        .putString(WRAPPED, Base64.encodeToString(blob, Base64.NO_WRAP))
                        .apply()
                    invoke.resolve(statusObject())
                } catch (e: Exception) {
                    invoke.reject("wrap_failed:${e.message}")
                }
            }

            override fun error(code: Int, message: String) {
                invoke.reject("biometric_error:$code:$message")
            }
        })
    }

    @Command
    fun disable(invoke: Invoke) {
        resetKey()
        invoke.resolve(statusObject())
    }

    @Command
    fun unlock(invoke: Invoke) {
        if (!supported()) {
            invoke.reject("unsupported")
            return
        }
        val encoded = prefs.getString(WRAPPED, null)
        if (encoded == null) {
            invoke.reject("not_enabled")
            return
        }
        val blob = try {
            Base64.decode(encoded, Base64.NO_WRAP)
        } catch (_: Exception) {
            null
        }
        if (blob == null || blob.size < IV_LEN + 16) {
            resetKey()
            invoke.reject("key_invalidated")
            return
        }
        val iv = blob.copyOfRange(0, IV_LEN)
        val ciphertext = blob.copyOfRange(IV_LEN, blob.size)
        val key = try {
            keyStore.getKey(ALIAS, null) as? SecretKey
        } catch (_: Exception) {
            null
        }
        if (key == null) {
            resetKey()
            invoke.reject("key_invalidated")
            return
        }
        val host = activity as? FragmentActivity
        if (host == null) {
            invoke.reject("no_activity")
            return
        }
        val cipher = try {
            Cipher.getInstance(TRANSFORMATION).apply {
                init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, iv))
            }
        } catch (_: Exception) {
            resetKey()
            invoke.reject("key_invalidated")
            return
        }
        prompt(host, cipher, object : Outcome {
            override fun success(authorized: Cipher) {
                try {
                    val vaultKey = authorized.doFinal(ciphertext)
                    if (vaultKey.size != 32) {
                        invoke.reject("bad_key")
                        return
                    }
                    val array = JSONArray()
                    vaultKey.forEach { array.put(it.toInt() and 0xff) }
                    val out = JSObject()
                    out.put("key", array)
                    invoke.resolve(out)
                } catch (e: Exception) {
                    invoke.reject("unwrap_failed:${e.message}")
                }
            }

            override fun error(code: Int, message: String) {
                invoke.reject("biometric_error:$code:$message")
            }
        })
    }

    private fun supported(): Boolean = Build.VERSION.SDK_INT >= Build.VERSION_CODES.R

    private fun encryptCipher(): Cipher =
        Cipher.getInstance(TRANSFORMATION).apply {
            init(Cipher.ENCRYPT_MODE, getOrCreateKey())
        }

    private fun getOrCreateKey(): SecretKey {
        (keyStore.getEntry(ALIAS, null) as? KeyStore.SecretKeyEntry)?.secretKey?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        val spec = KeyGenParameterSpec.Builder(
            ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setUserAuthenticationRequired(true)
            .setInvalidatedByBiometricEnrollment(true)
            .setUnlockedDeviceRequired(true)
            .setUserAuthenticationParameters(
                0,
                KeyProperties.AUTH_BIOMETRIC_STRONG or KeyProperties.AUTH_DEVICE_CREDENTIAL
            )
            .build()
        generator.init(spec)
        return generator.generateKey()
    }

    private fun resetKey() {
        prefs.edit().remove(WRAPPED).apply()
        try {
            if (keyStore.containsAlias(ALIAS)) keyStore.deleteEntry(ALIAS)
        } catch (_: Exception) {
        }
    }

    private fun statusObject(): JSObject {
        val available: Boolean
        val reason: String?
        if (!supported()) {
            available = false
            reason = "需要 Android 11 及以上系统"
        } else {
            val can = BiometricManager.from(activity).canAuthenticate(AUTHENTICATORS)
            available = can == BiometricManager.BIOMETRIC_SUCCESS
            reason = when (can) {
                BiometricManager.BIOMETRIC_SUCCESS -> null
                BiometricManager.BIOMETRIC_ERROR_NO_HARDWARE -> "此设备不支持生物识别"
                BiometricManager.BIOMETRIC_ERROR_HW_UNAVAILABLE -> "生物识别暂时不可用"
                BiometricManager.BIOMETRIC_ERROR_NONE_ENROLLED -> "请先在系统设置中录入指纹或面容"
                else -> "生物识别不可用"
            }
        }
        val enabled = available && prefs.contains(WRAPPED) && keyStore.containsAlias(ALIAS)
        val out = JSObject()
        out.put("available", available)
        out.put("enabled", enabled)
        if (reason != null) {
            out.put("reason", reason)
        }
        return out
    }

    private interface Outcome {
        fun success(authorized: Cipher)
        fun error(code: Int, message: String)
    }

    private fun prompt(host: FragmentActivity, cipher: Cipher, outcome: Outcome) {
        val prompt = BiometricPrompt(
            host,
            ContextCompat.getMainExecutor(host),
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    outcome.success(result.cryptoObject?.cipher ?: cipher)
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    outcome.error(errorCode, errString.toString())
                }

                override fun onAuthenticationFailed() {
                }
            }
        )
        val info = BiometricPrompt.PromptInfo.Builder()
            .setTitle("解锁 passm")
            .setSubtitle("使用指纹、面容或设备 PIN/图案")
            .setAllowedAuthenticators(AUTHENTICATORS)
            .build()
        prompt.authenticate(info, BiometricPrompt.CryptoObject(cipher))
    }

    private companion object {
        const val ALIAS = "passm_biometric_key"
        const val WRAPPED = "wrapped_vault_key"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val IV_LEN = 12
        val AUTHENTICATORS: Int =
            BiometricManager.Authenticators.BIOMETRIC_STRONG or
                BiometricManager.Authenticators.DEVICE_CREDENTIAL
    }
}
