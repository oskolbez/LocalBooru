$ErrorActionPreference = 'Stop'
if ($env:ANDROID_SDK_ROOT) { $Sdk = $env:ANDROID_SDK_ROOT }
elseif ($env:ANDROID_HOME) { $Sdk = $env:ANDROID_HOME }
else { $Sdk = "$env:LOCALAPPDATA\Android\Sdk" }
$BuildTools = (Get-ChildItem "$Sdk\build-tools" -Directory | Sort-Object Name -Descending | Select-Object -First 1).FullName
if (-not $BuildTools) { throw "Android build-tools not found under $Sdk\build-tools (install via Android SDK Manager or set ANDROID_SDK_ROOT)" }
$AndroidJar = "$Sdk\platforms\android-34\android.jar"
$Root = $PSScriptRoot
$RepoRoot = Split-Path $Root -Parent
$ApkOut = Join-Path $RepoRoot "LocalBooru.apk"
$Build = "$Root\build"

New-Item -ItemType Directory -Force -Path "$Root\res\mipmap-mdpi", "$Root\res\mipmap-hdpi", "$Root\res\mipmap-xhdpi", "$Root\res\mipmap-xxhdpi", "$Root\res\mipmap-xxxhdpi", "$Root\res\mipmap-anydpi-v26", "$Root\res\drawable", "$Build\res_compiled", "$Build\gen", "$Build\classes", "$Build\dex" | Out-Null

# 1. Generate launcher icons from <repo-root>\icon.png (all densities + adaptive)
python "$Root\make_icon.py"

# 2. Compile resources with aapt2
& "$BuildTools\aapt2.exe" compile --dir "$Root\res" -o "$Build\res_compiled\resources.zip"
& "$BuildTools\aapt2.exe" link -o "$Build\unaligned.apk" -I $AndroidJar --manifest "$Root\AndroidManifest.xml" --java "$Build\gen" "$Build\res_compiled\resources.zip"

# 3. Compile Java sources (-source 8 -target 8 for universal d8 compatibility!)
Remove-Item "$Build\classes\*" -Recurse -Force -ErrorAction SilentlyContinue
$javaFiles = @(Get-ChildItem "$Root\src" -Recurse -Filter *.java | ForEach-Object { $_.FullName }) + @("$Build\gen\com\localbooru\app\R.java")
javac -source 8 -target 8 -encoding UTF-8 -cp $AndroidJar -d "$Build\classes" $javaFiles

# 4. Convert .class -> classes.dex with d8
$classFiles = Get-ChildItem "$Build\classes" -Recurse -Filter *.class | ForEach-Object { $_.FullName }
& "$BuildTools\d8.bat" --lib $AndroidJar --output "$Build\dex" $classFiles

# 5. Add classes.dex into unaligned.apk
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::Open("$Build\unaligned.apk", 'Update')
[System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, "$Build\dex\classes.dex", "classes.dex", [System.IO.Compression.CompressionLevel]::Optimal) | Out-Null
$zip.Dispose()

# 6. Zipalign
& "$BuildTools\zipalign.exe" -f 4 "$Build\unaligned.apk" "$Build\aligned.apk"

# 7. Generate debug keystore if needed & sign APK with apksigner
$Keystore = "$Root\debug.keystore"
if (-not (Test-Path $Keystore)) {
    $kt = (Get-ChildItem "C:\Program Files\Java\*\bin\keytool.exe" -ErrorAction SilentlyContinue | Select-Object -First 1).FullName
    if (-not $kt) { $kt = "keytool" }
    & $kt -genkeypair -keystore $Keystore -storepass android -alias androiddebugkey -keypass android -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=LocalBooru,O=Local,C=RU" 2>$null
}
& "$BuildTools\apksigner.bat" sign --ks $Keystore --ks-pass pass:android --key-pass pass:android --out $ApkOut "$Build\aligned.apk"
& "$BuildTools\apksigner.bat" verify $ApkOut
Get-Item $ApkOut | Select-Object FullName, Length
