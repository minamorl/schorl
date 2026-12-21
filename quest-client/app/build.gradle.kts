import com.android.build.api.artifact.ArtifactTransformationRequest
import com.android.build.api.artifact.SingleArtifact
import javax.inject.Inject
import org.gradle.api.file.FileSystemOperations
import org.gradle.process.ExecOperations

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

abstract class SignQuestApks @Inject constructor(
    private val exec: ExecOperations,
    private val files: FileSystemOperations,
) : DefaultTask() {
    @get:InputDirectory
    abstract val inputApks: DirectoryProperty

    @get:OutputDirectory
    abstract val signedApks: DirectoryProperty

    @get:InputFile
    abstract val signScript: RegularFileProperty

    @get:Internal
    abstract val transformation: Property<ArtifactTransformationRequest<SignQuestApks>>

    @TaskAction
    fun sign() {
        // A failed build must not leave an APK from a previous signing configuration.
        files.delete { delete(signedApks) }
        transformation.get().submit(this) { artifact ->
            val input = File(artifact.outputFile)
            val output = signedApks.file(input.nameWithoutExtension.removeSuffix("-unsigned") + ".apk").get().asFile
            exec.exec {
                commandLine("bash", signScript.get().asFile, input, output)
            }
            output
        }
    }
}

android {
    namespace = "dev.minamorl.schorl.quest"
    compileSdk = 35
    ndkVersion = "27.2.12479018"

    defaultConfig {
        applicationId = "dev.minamorl.schorl.quest"
        minSdk = 29
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"

        ndk {
            abiFilters += listOf("arm64-v8a")
        }
        externalNativeBuild {
            cmake {
                cppFlags += listOf("-std=c++17", "-O2", "-Wall")
                arguments += listOf("-DANDROID_STL=c++_shared")
            }
        }
    }

    buildFeatures {
        prefab = true
    }

    externalNativeBuild {
        cmake {
            path = file("src/main/cpp/CMakeLists.txt")
            version = "3.22.1"
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    buildTypes {
        // AGP registers installDebug only with its debug signing config. Its
        // input is the final SingleArtifact.APK, after our signing transform.
        release {
            isMinifyEnabled = false
        }
    }

    testOptions {
        unitTests.isReturnDefaultValues = true
    }
}

androidComponents.onVariants { variant ->
    val variantName = variant.name.replaceFirstChar(Char::uppercaseChar)
    val signApks = tasks.register<SignQuestApks>("signQuest${variantName}Apks") {
        signScript.set(rootProject.layout.projectDirectory.file("../scripts/sign-quest-apk.sh"))
        doNotTrackState("Each APK build must sign and verify with the supplied credentials.")
    }
    val request = variant.artifacts.use(signApks)
        .wiredWithDirectories(SignQuestApks::inputApks, SignQuestApks::signedApks)
        .toTransformMany(SingleArtifact.APK)
    signApks.configure { transformation.set(request) }
}

dependencies {
    implementation("org.khronos.openxr:openxr_loader_for_android:1.1.65")
    testImplementation("junit:junit:4.13.2")
}
