param([string]$BinaryPath = "$PSScriptRoot/../target/debug/tg.exe")

$ErrorActionPreference = 'Stop'
$executable = (Resolve-Path -LiteralPath $BinaryPath).Path
$targetDirectory = [IO.Path]::GetFullPath("$PSScriptRoot/../target")
$testIdentifier = 'u' + [guid]::NewGuid().ToString('N')
$projectDirectory = Join-Path $targetDirectory ('up-build-test-' + $testIdentifier)
$artifactNamespace = Join-Path $env:USERPROFILE '.m2/repository/test/tg/up'
$installedArtifacts = Join-Path $artifactNamespace $testIdentifier
$groupId = 'test.tg.up.' + $testIdentifier
$utf8 = New-Object Text.UTF8Encoding($false)

function Write-FixtureFile([string]$RelativePath, [string]$Contents) {
    $destination = Join-Path $projectDirectory $RelativePath
    [IO.Directory]::CreateDirectory((Split-Path -Parent $destination)) | Out-Null
    [IO.File]::WriteAllText($destination, $Contents.Replace('TEST_GROUP', $groupId), $utf8)
}

function Assert-Probe([string]$Expected) {
    $ErrorActionPreference = 'Continue'
    $output = & $executable --project $projectDirectory up probe 2>&1
    $buildExitCode = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($buildExitCode -ne 0 -or $output -notcontains $Expected) {
        throw "Expected $Expected; received: $($output -join [Environment]::NewLine)"
    }
    Write-Output $Expected
}

try {
    Write-FixtureFile 'tg.toml' @'
name = 'up-build-test'
[services.probe]
dir = 'probe'
runner = 'maven'
'@
    Write-FixtureFile '.mvn/maven.config' "-o`n-B`n-ntp`n"
    Write-FixtureFile 'bom/pom.xml' @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>TEST_GROUP</groupId><artifactId>bom</artifactId><version>1</version><packaging>pom</packaging>
  <modules><module>common</module></modules>
  <properties><maven.compiler.release>17</maven.compiler.release><project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>
  <build><pluginManagement><plugins>
    <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-compiler-plugin</artifactId><version>3.13.0</version></plugin>
    <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-resources-plugin</artifactId><version>3.3.1</version></plugin>
    <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-install-plugin</artifactId><version>3.1.2</version></plugin>
    <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-jar-plugin</artifactId><version>3.4.2</version></plugin>
    <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-surefire-plugin</artifactId><version>3.2.5</version></plugin>
    <plugin><groupId>org.springframework.boot</groupId><artifactId>spring-boot-maven-plugin</artifactId><version>4.0.2</version></plugin>
  </plugins></pluginManagement></build>
</project>
'@
    Write-FixtureFile 'bom/common/pom.xml' @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent><groupId>TEST_GROUP</groupId><artifactId>bom</artifactId><version>1</version></parent>
  <artifactId>common</artifactId>
</project>
'@
    Write-FixtureFile 'probe/pom.xml' @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent><groupId>TEST_GROUP</groupId><artifactId>bom</artifactId><version>1</version><relativePath>../bom/pom.xml</relativePath></parent>
  <artifactId>probe</artifactId>
  <dependencies><dependency><groupId>TEST_GROUP</groupId><artifactId>common</artifactId><version>1</version></dependency></dependencies>
  <build><plugins><plugin><groupId>org.springframework.boot</groupId><artifactId>spring-boot-maven-plugin</artifactId></plugin></plugins></build>
</project>
'@
    Write-FixtureFile 'bom/common/src/main/java/Shared.java' 'public class Shared { public static String value() { return "first"; } }'
    Write-FixtureFile 'bom/common/src/main/resources/data.sql' 'first-resource'
    Write-FixtureFile 'probe/src/main/java/Probe.java' @'
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
public class Probe {
    public static void main(String[] args) throws Exception {
        Files.writeString(Path.of("started.txt"), "started");
        try (var resource = Probe.class.getResourceAsStream("/data.sql")) {
            System.out.println("UP_PROBE=" + Shared.value() + ":" + new String(resource.readAllBytes(), StandardCharsets.UTF_8));
        }
    }
}
'@
    # This invalid test must not prevent a development startup or be silently reused.
    Write-FixtureFile 'probe/src/test/java/InvalidTest.java' 'this is deliberately invalid Java'
    Assert-Probe 'UP_PROBE=first:first-resource'
    if (Test-Path -LiteralPath (Join-Path $projectDirectory 'probe/target/test-classes/InvalidTest.class')) {
        throw 'Development startup unexpectedly compiled tests'
    }

    Write-FixtureFile 'bom/common/src/main/java/Shared.java' 'public class Shared { public static String value() { return "second"; } }'
    # A newer unrelated jar used to hide the changed source in tg's freshness check.
    Write-FixtureFile 'bom/common/target/unrelated.jar' 'not an input'
    [IO.File]::SetLastWriteTimeUtc((Join-Path $projectDirectory 'bom/common/target/unrelated.jar'), [DateTime]::UtcNow.AddHours(1))
    Assert-Probe 'UP_PROBE=second:first-resource'

    Write-FixtureFile 'bom/common/src/main/resources/data.sql' 'updated-resource'
    Assert-Probe 'UP_PROBE=second:updated-resource'

    # Reinstall even when target jars exist but the local repository lost its copy.
    $resolvedArtifacts = [IO.Path]::GetFullPath($installedArtifacts)
    if ([IO.Path]::GetDirectoryName($resolvedArtifacts) -ne [IO.Path]::GetFullPath($artifactNamespace)) { throw 'Unexpected artifact path' }
    Remove-Item -LiteralPath $resolvedArtifacts -Recurse -Force
    Assert-Probe 'UP_PROBE=second:updated-resource'

    Write-FixtureFile 'bom/common/src/main/java/Shared.java' 'invalid production source'
    Write-FixtureFile 'probe/started.txt' 'must-not-start'
    $ErrorActionPreference = 'Continue'
    $output = & $executable --project $projectDirectory up probe 2>&1
    $buildExitCode = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($buildExitCode -eq 0 -or [IO.File]::ReadAllText((Join-Path $projectDirectory 'probe/started.txt')) -ne 'must-not-start') {
        throw "A failed BOM build must stop startup: $($output -join ' ')"
    }
    Write-Output 'Passed: main compilation, shared source/resource changes, missing installed artifacts, test skipping and startup aborted on BOM failure.'
} finally {
    $resolvedProject = [IO.Path]::GetFullPath($projectDirectory)
    $resolvedArtifacts = [IO.Path]::GetFullPath($installedArtifacts)
    if ([IO.Path]::GetDirectoryName($resolvedProject) -ne $targetDirectory) { throw 'Test directory outside target' }
    if ([IO.Path]::GetDirectoryName($resolvedArtifacts) -ne [IO.Path]::GetFullPath($artifactNamespace)) { throw 'Unexpected artifact path' }
    if (Test-Path -LiteralPath $resolvedProject) { Remove-Item -LiteralPath $resolvedProject -Recurse -Force }
    if (Test-Path -LiteralPath $resolvedArtifacts) { Remove-Item -LiteralPath $resolvedArtifacts -Recurse -Force }
}
