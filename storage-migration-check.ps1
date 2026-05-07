param(
	[string[]]$Paths = @("src\hyper"),
	[string[]]$ExcludePaths = @("src/hyper/storage.rs"),
	[int]$Top = 25,
	[switch]$FailOnFindings,
	[switch]$Json
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
Push-Location $repoRoot
try {
	$rules = @(
		[pscustomobject]@{
			Name = "Direct SQLite open"
			Pattern = "Connection::open_with_flags\(|Connection::open\("
			Weight = 100
			Guidance = "Route SQLite access through archive-owned storage adapters instead of path-based rusqlite opens."
		}
		[pscustomobject]@{
			Name = "Direct file open"
			Pattern = "File::open|OpenOptions::new"
			Weight = 80
			Guidance = "Route byte reads through storage whole-file or range APIs."
		}
		[pscustomobject]@{
			Name = "Direct whole-file read"
			Pattern = "std::fs::read_to_string|std::fs::read\(|fs::read\("
			Weight = 70
			Guidance = "Use storage whole-file reads so caching, metrics, and policy stay centralized."
		}
		[pscustomobject]@{
			Name = "Direct metadata or directory enumeration"
			Pattern = "std::fs::metadata|std::fs::read_dir"
			Weight = 40
			Guidance = "Use storage-owned stat and read_dir APIs for backup-root metadata access."
		}
		[pscustomobject]@{
			Name = "Path capability boolean"
			Pattern = "\.exists\(|\.is_file\(|\.is_dir\("
			Weight = 20
			Guidance = "Replace backup-root path booleans with storage queries so raw paths stay metadata-only."
		}
	)

	$resolvedPaths = @()
	foreach ($path in $Paths) {
		if (-not (Test-Path -LiteralPath $path)) {
			throw "Path not found: $path"
		}
		$resolvedPaths += $path
	}

	$normalizedExcludePaths = $ExcludePaths | ForEach-Object {
		($_ -replace '\\', '/').Trim()
	}

	$excludeLinePatterns = @(
		'\bmetadata\.is_file\(',
		'\bmetadata\.is_dir\(',
		'\bsidecar_metadata\.is_file\(',
		'\.metadata\(\)\.is_file\(',
		'\.metadata\(\)\.is_dir\(',
		'\bstorage\.is_file\(',
		'\bstorage\.is_dir\(',
		'\.storage\(\)\.is_file\(',
		'\.storage\(\)\.is_dir\(',
		'absolute_destination\.is_dir\(',
		'Connection::open_with_flags_and_vfs\(',
		'expect\("temp db should open"\)'
	)

	function Test-IsExcludedFinding {
		param(
			[Parameter(Mandatory = $true)]
			$Finding
		)

		$normalizedPath = ($Finding.Path -replace '\\', '/').Trim()
		if ($normalizedExcludePaths -contains $normalizedPath) {
			return $true
		}

		foreach ($pattern in $excludeLinePatterns) {
			if ($Finding.Text -match $pattern) {
				return $true
			}
		}

		return $false
	}

	function Invoke-RipgrepRuleSearch {
		param(
			[Parameter(Mandatory = $true)]
			$Rule,
			[Parameter(Mandatory = $true)]
			[string[]]$SearchPaths
		)

		$rg = Get-Command rg -ErrorAction SilentlyContinue
		if ($null -eq $rg) {
			return $null
		}

		$arguments = @(
			"--line-number",
			"--no-heading",
			"--color",
			"never",
			"--glob",
			"*.rs",
			"--pcre2",
			$Rule.Pattern
		) + $SearchPaths

		$output = & $rg.Source @arguments
		if ($LASTEXITCODE -gt 1) {
			throw "rg failed while scanning for '$($Rule.Name)' with exit code $LASTEXITCODE"
		}

		if ($LASTEXITCODE -eq 1 -or [string]::IsNullOrWhiteSpace(($output | Out-String))) {
			return @()
		}

		$findings = @()
		foreach ($line in $output) {
			if ($line -match '^(?<Path>.+?):(?<Line>\d+):(?<Text>.*)$') {
				$findings += [pscustomobject]@{
					Rule = $Rule.Name
					Weight = $Rule.Weight
					Guidance = $Rule.Guidance
					Path = $matches.Path
					Line = [int]$matches.Line
					Text = $matches.Text.Trim()
				}
			}
		}

		return $findings
	}

	function Invoke-SelectStringRuleSearch {
		param(
			[Parameter(Mandatory = $true)]
			$Rule,
			[Parameter(Mandatory = $true)]
			[string[]]$SearchPaths
		)

		$findings = @()
		$files = foreach ($searchPath in $SearchPaths) {
			Get-ChildItem -LiteralPath $searchPath -Recurse -File -Filter *.rs
		}

		foreach ($file in $files) {
			foreach ($match in Select-String -Path $file.FullName -Pattern $Rule.Pattern -AllMatches) {
				$relativePath = Resolve-Path -LiteralPath $file.FullName -Relative
				if ($relativePath.StartsWith('.\')) {
					$relativePath = $relativePath.Substring(2)
				}
				$findings += [pscustomobject]@{
					Rule = $Rule.Name
					Weight = $Rule.Weight
					Guidance = $Rule.Guidance
					Path = $relativePath -replace '\\', '/'
					Line = [int]$match.LineNumber
					Text = $match.Line.Trim()
				}
			}
		}

		return $findings
	}

	$findings = @()
	foreach ($rule in $rules) {
		$ruleFindings = Invoke-RipgrepRuleSearch -Rule $rule -SearchPaths $resolvedPaths
		if ($null -eq $ruleFindings) {
			$ruleFindings = Invoke-SelectStringRuleSearch -Rule $rule -SearchPaths $resolvedPaths
		}
		$findings += $ruleFindings
	}

	$findings = $findings | Where-Object { -not (Test-IsExcludedFinding $_) }

	$findings = $findings |
		Sort-Object Path, Line, Rule -Unique |
		Sort-Object @{ Expression = "Weight"; Descending = $true }, Path, Line

	$fileSummaries = $findings |
		Group-Object Path |
		ForEach-Object {
			$score = ($_.Group | Measure-Object -Property Weight -Sum).Sum
			$topRules = $_.Group |
				Group-Object Rule |
				Sort-Object @{ Expression = "Count"; Descending = $true }, @{ Expression = "Name"; Descending = $false } |
				ForEach-Object { "{0} x{1}" -f $_.Name, $_.Count }
			[pscustomobject]@{
				Path = $_.Name
				Score = [int]$score
				Findings = $_.Count
				Rules = $topRules -join ", "
			}
		} |
		Sort-Object @{ Expression = "Score"; Descending = $true }, @{ Expression = "Findings"; Descending = $true }, Path

	$summary = [pscustomobject]@{
		ScannedPaths = $resolvedPaths
		FindingCount = @($findings).Count
		FileCount = @($fileSummaries).Count
		TopFiles = @($fileSummaries | Select-Object -First $Top)
		Findings = @($findings | Select-Object -First $Top)
	}

	if ($Json) {
		$summary | ConvertTo-Json -Depth 5
	} else {
		Write-Host -ForegroundColor Cyan "Storage migration scan"
		Write-Host "Scanned paths: $($resolvedPaths -join ', ')"
		Write-Host "Findings: $(@($findings).Count) across $(@($fileSummaries).Count) files"
		Write-Host ""

		if (@($fileSummaries).Count -eq 0) {
			Write-Host -ForegroundColor Green "No direct-I/O migration findings detected in the scanned scope."
		} else {
			Write-Host -ForegroundColor Yellow "Priority files"
			foreach ($file in $fileSummaries | Select-Object -First $Top) {
				Write-Host ("[{0,4}] {1} ({2} findings; {3})" -f $file.Score, $file.Path, $file.Findings, $file.Rules)
			}

			Write-Host ""
			Write-Host -ForegroundColor Yellow "Top findings"
			foreach ($finding in $findings | Select-Object -First $Top) {
				Write-Host ("[{0,3}] {1}:{2} {3}" -f $finding.Weight, $finding.Path, $finding.Line, $finding.Text)
			}

			Write-Host ""
			Write-Host -ForegroundColor DarkGray "These findings are migration signals. Some may be test-only or otherwise intentional, but every hit should be triaged before the storage boundary is considered complete."
		}
	}

	if ($FailOnFindings -and @($findings).Count -gt 0) {
		throw "Storage migration findings remain. Rerun without -FailOnFindings to inspect the report."
	}
}
finally {
	Pop-Location
}