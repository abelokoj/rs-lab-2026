plugins {
    `java-library`
}

group = "org.rupdf"
version = "0.1.0"

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(17))
    }
    withSourcesJar()
    withJavadocJar()
}

sourceSets {
    main {
        java.setSrcDirs(listOf("java"))
        java.exclude("**/*Test.java")
    }
    test {
        java.setSrcDirs(listOf("java"))
        java.include("**/*Test.java")
    }
}

repositories {
    mavenCentral()
}

dependencies {
    testImplementation("org.junit.jupiter:junit-jupiter:5.11.4")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

tasks.test {
    useJUnitPlatform()
    systemProperty(
        "rupdf.library.path",
        System.getProperty("rupdf.library.path", "")
    )
}
