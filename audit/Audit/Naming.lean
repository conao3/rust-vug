import Leanassay
import LeanRustGen.Embed.vug.h94a0f4b351753ceb.model

private def registryString : Plausible.Gen String := do
  let chars := "abcdefghijklmnopqrstuvwxyz0123456789+._-".toList
  return String.ofList (← Plausible.Gen.listOf (Plausible.Gen.elements chars (by decide)))

local instance (priority := high) : Plausible.Arbitrary String where
  arbitrary := Plausible.Gen.oneOf #[
    Plausible.String.Arbitrary.arbitrary,
    registryString,
    Plausible.Gen.elements ["a", "ab", "abc", "a-b", "1", "1.2", "1.2-rc1"] (by decide)
  ]

#assay model.validName using
  model.validName_hello
  model.validName_single
  model.validName_empty
  model.validName_upper
  model.validName_slash
  model.validName_star_suffix
  model.validName_dot
  model.validName_dotdot
  model.validName_long
  model.validName_max
  model.validName_inner
  model.validName_bad_inner
  model.validName_dotdot_inner
  model.validName_leading_dot
  model.validName_toList
  model.validName_no_slash
  model.validName_no_upper
  model.validName_nonempty
  model.validName_toList_ne_nil

#assay model.validVersion using
  model.validVersion_example
  model.validVersion_upper
  model.validVersion_tilde
  model.validVersion_empty
  model.validVersion_star_suffix
  model.validVersion_slash
  model.validVersion_inner
  model.validVersion_bad_inner
  model.validVersion_leading_dot
  model.validVersion_dotdot
  model.validVersion_max
  model.validVersion_long
  model.validVersion_toList
  model.validVersion_no_slash
  model.validVersion_nonempty
  model.validVersion_toList_ne_nil

#assay model.shard using
  model.shard_hello
  model.shard_single
  model.shard_two
  model.packageDir_hello
  model.packageDir_single
  model.versionPath_hello
  model.shard_toList
  model.shard_length
  model.prefixLen

#assay model.packageDir using
  model.packageDir_hello
  model.packageDir_single
  model.versionPath_hello
  model.packageDir_toList
  model.packageDir_toList_inj
  model.packageDir_inj
  model.packageDir_no_prefix

#assay model.versionPath using
  model.versionPath_hello
  model.packageDir_hello
  model.packageDir_single
  model.versionPath_toList
  model.packageDir_toList
  model.packageDir_toList_inj
  model.packageDir_inj
  model.packageDir_no_prefix
  model.packageDir_suffix
  model.versionPath_inj
