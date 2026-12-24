if [ -n "${KUMOBA_LOGIN_PATH:-}" ]; then
  PATH="$KUMOBA_LOGIN_PATH"
  export PATH
  unset KUMOBA_LOGIN_PATH
fi
