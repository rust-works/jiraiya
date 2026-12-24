- **`convert splice` writes edited ADF back into its JFM source**: it rewrites only the blocks
  that differ, keeping the rest of the file and its frontmatter byte for byte, and reports when
  JFM cannot say the edit exactly.
