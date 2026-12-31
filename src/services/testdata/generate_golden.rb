# Homebrew's own service files for the formulae in `service_golden.json`.
#
#   scripts/sandbox.sh create target/sb-ab && scripts/sandbox.sh brew target/sb-ab
#   (that sandbox's environment) prefix/bin/brew ruby generate_golden.rb OUT_DIR
#
# The fixtures hold this output with the sandbox's prefix and home replaced by
# /opt/homebrew and /Users/fastbrew, next to the API's `service_*` fields.
require "formula"

out = Pathname(ARGV.fetch(0))
out.mkpath
names = JSON.parse(File.read("#{__dir__}/service_golden.json")).keys
names.each do |name|
  service = Formulary.factory(name).service
  (out/"#{name}.plist").write service.to_plist
  (out/"#{name}.service").write service.to_systemd_unit
  (out/"#{name}.timer").write service.to_systemd_timer if service.timed?
  (out/"#{name}.meta").write [service.plist_name, service.service_name, service.manual_command].join("\n")
end
