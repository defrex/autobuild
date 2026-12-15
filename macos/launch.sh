# Ghostty passes both paths as environment values, never as shell source.
set -eu
cd -- "${AUTOBUILD_FOLDER:?}"
exec "${AUTOBUILD_BINARY:?}" up --choose="$AUTOBUILD_FOLDER"
