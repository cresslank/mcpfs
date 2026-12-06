# The generator supplies driver, required_names and set_value_type.
show_help() {
  local line
  {
    IFS= read -r line # Shebang.
    while IFS= read -r line; do
      case $line in
        '# '*) printf '%s\n' "${line:2}" ;;
        '#') printf '\n' ;;
        *) break ;; # End of the header.
      esac
    done
  } < "${BASH_SOURCE[0]}"
}

usage_error() {
  printf '%s\n' "$1" "Run this tool with --help for usage." >&2
  exit 2
}

fields=()
raw=()
pretty=
json=
media_dir=
declared_options=
local_options=true
while (( $# )); do
  if [[ $local_options == true ]]; then
    case $1 in
      --help) show_help; exit ;;
      --help=*) usage_error '--help takes no value.' ;;
      --json)
        [[ -z $json ]] || usage_error 'Duplicate option --json.'
        json=true
        shift
        continue
        ;;
      --json=*) usage_error '--json takes no value.' ;;
      --media-dir|--media-dir=*)
        [[ -z $media_dir ]] || usage_error 'Duplicate option --media-dir.'
        if [[ $1 == *=* ]]; then
          media_dir=${1#*=}
        else
          (( $# >= 2 )) && [[ $2 != --* ]] || usage_error '--media-dir needs a directory. Use --media-dir=DIR for a path starting with --.'
          shift
          media_dir=$1
        fi
        [[ -n $media_dir ]] || usage_error '--media-dir needs a directory.'
        shift
        continue
        ;;
      --) local_options=false; shift; continue ;;
    esac
  fi
  if [[ $1 != --* ]]; then
    (( ${#fields[@]} == 0 )) || usage_error 'Expected an option of the form --name VALUE or --name=VALUE.'
    (( ${#raw[@]} == 0 )) || usage_error 'Pass one JSON object, or use --name VALUE options.'
    raw+=("$1")
    shift
    continue
  fi

  option=${1#--}
  name=${option%%=*}
  [[ -n $name ]] || usage_error 'Expected a name after --.'
  if [[ $local_options == true && $name == pretty ]]; then
    [[ -z $pretty ]] || usage_error 'Duplicate option --pretty.'
    pretty=true
    if [[ $option == *=* ]]; then
      pretty=${option#*=}
    elif [[ ${2-} == true || ${2-} == false ]]; then
      shift
      pretty=$1
    fi
    [[ $pretty == true || $pretty == false ]] || usage_error '--pretty expects true or false.'
    shift
    continue
  fi

  (( ${#raw[@]} == 0 )) || usage_error 'Pass one JSON object, or use --name VALUE options.'
  set_value_type "$name"
  case $value_type in
    forbidden) usage_error "unknown option --$name. Declared options: ${declared_options:-none}." ;;
    json-only) usage_error "Cannot infer the type of --$name. Pass a JSON object as an argument or use - to read JSON from stdin." ;;
  esac
  if [[ $option == *=* ]]; then
    value=${option#*=}
  elif [[ "|$value_type|" == *'|boolean|'* && ( $# == 1 || $2 == --* ) ]]; then
    value=true
  else
    (( $# >= 2 )) && [[ $2 != --* ]] || usage_error "--$name needs a value. Use --$name=VALUE for a value starting with --."
    shift
    value=$1
  fi
  fields+=("$name" "$value_type" "$value")
  shift
done

args=(invoke "$0")
if (( ${#fields[@]} == 0 && ${#raw[@]} == 0 )); then
  usage_error 'Pass {} for a call without arguments, --name VALUE options, a JSON object, or - to read JSON from stdin.'
fi
if [[ $required_names == '!' ]]; then
  usage_error 'Cannot check the required arguments for this tool.'
fi
if [[ $pretty == true ]]; then args+=(--pretty); fi
if [[ $json == true ]]; then args+=(--json); fi
if [[ -n $media_dir ]]; then args+=(--media-dir "$media_dir"); fi
if [[ -n $required_names ]]; then args+=(--required "$required_names"); fi
if (( ${#fields[@]} )); then
  args+=(--fields "${fields[@]}")
else
  args+=("${raw[@]}")
fi
exec "$driver" "${args[@]}"
