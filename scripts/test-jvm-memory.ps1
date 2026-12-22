param([string]$BinaryPath = "$PSScriptRoot/../target/release/tg.exe")

$ErrorActionPreference = 'Stop'
$executable = (Resolve-Path -LiteralPath $BinaryPath).Path
$targetDirectory = [IO.Path]::GetFullPath("$PSScriptRoot/../target")
$projectDirectory = Join-Path $targetDirectory ('jvm-memory-test-' + [guid]::NewGuid().ToString('N'))
$sourceDirectory = Join-Path $projectDirectory 'src/main/java'
$environmentDirectory = Join-Path $projectDirectory 'env'
$buildDirectory = Join-Path $projectDirectory 'target'
$utf8 = New-Object Text.UTF8Encoding($false)

try {
    @($sourceDirectory, $environmentDirectory, $buildDirectory) | ForEach-Object { [IO.Directory]::CreateDirectory($_) | Out-Null }
    [IO.File]::WriteAllText((Join-Path $projectDirectory 'tg.toml'), @'
name = 'jvm-memory-test'
[services.probe]
dir = '.'
runner = 'maven'
command = 'mvn -o -q org.springframework.boot:spring-boot-maven-plugin:4.0.2:run -Dspring-boot.run.main-class=HeapProbe'
'@, $utf8)
    [IO.File]::WriteAllText((Join-Path $projectDirectory 'pom.xml'), @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>test.tg</groupId><artifactId>heap-probe</artifactId><version>1</version>
  <properties><maven.compiler.release>17</maven.compiler.release><project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>
  <build><plugins>
    <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-compiler-plugin</artifactId><version>3.14.1</version></plugin>
    <plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-resources-plugin</artifactId><version>3.3.1</version></plugin>
    <plugin><groupId>org.springframework.boot</groupId><artifactId>spring-boot-maven-plugin</artifactId><version>4.0.2</version>
      <configuration><jvmArguments>-Xmx768m -Xms256m</jvmArguments></configuration>
    </plugin>
  </plugins></build>
</project>
'@, $utf8)
    [IO.File]::WriteAllText((Join-Path $sourceDirectory 'HeapProbe.java'), @'
import java.lang.management.ManagementFactory;
import com.sun.management.HotSpotDiagnosticMXBean;
public class HeapProbe {
    public static void main(String[] arguments) throws Exception {
        var vm = ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean.class);
        var maximum = Long.parseLong(vm.getVMOption("MaxHeapSize").getValue()) / 1048576;
        var initial = Long.parseLong(vm.getVMOption("InitialHeapSize").getValue()) / 1048576;
        java.nio.file.Files.writeString(java.nio.file.Path.of("started.txt"), "started");
        System.out.println("HEAP_PROBE=" + maximum + ":" + initial + ":" + System.getProperty("tg.probe"));
    }
}
'@, $utf8)
    [IO.File]::WriteAllText((Join-Path $environmentDirectory '.env'), 'JAVA_TOOL_OPTIONS="-Xmx1024m -Xms512m -Dtg.probe=preserved"', $utf8)
    $cleanSentinel = Join-Path $buildDirectory 'keep-in-dry-run.txt'
    [IO.File]::WriteAllText($cleanSentinel, 'keep', $utf8)
    & $executable --project $projectDirectory --dry-run up probe --clean --max-heap 256 --min-heap 64 | Out-Null
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $cleanSentinel) -or (Test-Path -LiteralPath (Join-Path $projectDirectory 'started.txt'))) {
        throw 'Dry-run must neither start the JVM nor clean its target directory'
    }
    $ErrorActionPreference = 'Continue'
    & $executable --project $projectDirectory up missing-service --clean --max-heap 256 --min-heap 64 2>$null | Out-Null
    $invalidServiceExitCode = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($invalidServiceExitCode -eq 0 -or -not (Test-Path -LiteralPath $cleanSentinel)) {
        throw 'An invalid service must fail before cleaning any target directory'
    }
    foreach ($limits in @(@(256, 64), @(384, 128))) {
        $output = & $executable --project $projectDirectory up probe --max-heap $limits[0] --min-heap $limits[1]
        $expected = "HEAP_PROBE=$($limits[0]):$($limits[1]):preserved"
        if ($LASTEXITCODE -ne 0 -or $output -notcontains $expected) { throw "Expected $expected from the forked JVM; received: $($output -join ' ')" }
        Write-Output $expected
    }
    Write-Output 'JVM integration passed: real Spring Boot fork, conflicting POM/env flags, two heap sizes, safe dry-run and validation before cleaning.'
} finally {
    $resolvedProject = [IO.Path]::GetFullPath($projectDirectory)
    if (-not $resolvedProject.StartsWith($targetDirectory + [IO.Path]::DirectorySeparatorChar)) { throw 'Test directory outside target' }
    if (Test-Path -LiteralPath $resolvedProject) { Remove-Item -LiteralPath $resolvedProject -Recurse -Force }
}
