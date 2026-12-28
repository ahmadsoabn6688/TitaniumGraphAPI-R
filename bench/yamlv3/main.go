// Prints gopkg.in/yaml.v3's verdict on every case of the YAML test suite, so
// yaml_conformance can measure how closely the gateway's reader follows the
// library the Go gateway used. One line per case: "<id> <first> <stream>",
// each "ok" or "error": first = Unmarshal (the first document, as the Go
// gateway read its config), stream = a Decoder over every document.
//
// Usage: go run . <yaml-test-suite data dir>
package main

import (
	"bytes"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"gopkg.in/yaml.v3"
)

func verdict(err error) string {
	if err != nil {
		return "error"
	}
	return "ok"
}

func first(in []byte) error {
	var n yaml.Node
	return yaml.Unmarshal(in, &n)
}

func stream(in []byte) error {
	d := yaml.NewDecoder(bytes.NewReader(in))
	for {
		var n yaml.Node
		err := d.Decode(&n)
		if errors.Is(err, io.EOF) {
			return nil
		}
		if err != nil {
			return err
		}
	}
}

// safe turns a panic of yaml.v3 into an error.
func safe(f func([]byte) error, in []byte) (err error) {
	defer func() {
		if r := recover(); r != nil {
			err = fmt.Errorf("panic: %v", r)
		}
	}()
	return f(in)
}

func main() {
	root := os.Args[1]
	var ids []string
	filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		rel, _ := filepath.Rel(root, path)
		top := strings.Split(filepath.ToSlash(rel), "/")[0]
		if d.IsDir() && (top == "name" || top == "tags") {
			return filepath.SkipDir
		}
		if d.Name() == "in.yaml" {
			ids = append(ids, filepath.ToSlash(filepath.Dir(rel)))
		}
		return nil
	})
	sort.Strings(ids)
	for _, id := range ids {
		in, err := os.ReadFile(filepath.Join(root, id, "in.yaml"))
		if err != nil {
			panic(err)
		}
		fmt.Println(id, verdict(safe(first, in)), verdict(safe(stream, in)))
	}
}
